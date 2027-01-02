use crate::function::{Function, Functions};
use anyhow::Result;
use proc_macro2::{Delimiter, Spacing, TokenStream, TokenTree};
use std::collections::BTreeSet;
use syn::{
    Attribute, BinOp, Block, Expr, Item, Meta, Pat, Token, Type, UseTree,
    parse::Parser,
    punctuated::Punctuated,
    visit::{self, Visit},
};

pub struct Source {
    pub functions: Vec<Function>,
    pub defined: BTreeSet<String>,
    pub imports: Vec<Import>,
    pub paths: BTreeSet<Reference>,
}

pub struct Import {
    pub from: Reference,
    pub name: Option<String>,
}

impl Import {
    pub fn is_glob(&self) -> bool {
        self.name.is_none()
    }
}

#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Reference {
    pub inline_modules: Vec<String>,
    pub path: Vec<String>,
}

pub fn read(source: &str) -> Result<Source> {
    let file = syn::parse_file(source)?;
    let mut reader = Reader::default();
    reader.visit_file(&file);
    Ok(Source {
        functions: reader.functions.finish(),
        defined: file.items.iter().flat_map(defined_names).collect(),
        imports: reader.imports,
        paths: reader.paths,
    })
}

fn defined_names(item: &Item) -> Vec<String> {
    let ident = match item {
        Item::Const(i) => &i.ident,
        Item::Enum(i) => &i.ident,
        Item::Fn(i) => &i.sig.ident,
        Item::Mod(i) => &i.ident,
        Item::Static(i) => &i.ident,
        Item::Struct(i) => &i.ident,
        Item::Trait(i) => &i.ident,
        Item::Type(i) => &i.ident,
        Item::Macro(i) => return idents(i.mac.tokens.clone()),
        _ => return Vec::new(),
    };
    vec![ident.to_string()]
}

fn idents(tokens: TokenStream) -> Vec<String> {
    let ident = |token| match token {
        TokenTree::Ident(ident) => Some(ident.to_string()),
        _ => None,
    };
    tokens.into_iter().filter_map(ident).collect()
}

fn is_test(attributes: &[Attribute]) -> bool {
    attributes.iter().any(|attribute| {
        let path = attribute.path();
        path.segments.last().is_some_and(|s| s.ident == "test")
            || path.is_ident("cfg") && attribute.parse_args().is_ok_and(|meta| needs_test(&meta))
    })
}

fn needs_test(condition: &Meta) -> bool {
    let Meta::List(list) = condition else {
        return condition.path().is_ident("test");
    };
    let Ok(parts) = list.parse_args_with(Punctuated::<Meta, Token![,]>::parse_terminated) else {
        return false;
    };
    (list.path.is_ident("all") && parts.iter().any(needs_test))
        || (list.path.is_ident("any") && parts.iter().all(needs_test))
}

#[derive(Default)]
struct Reader {
    functions: Functions,
    inline_modules: Vec<String>,
    imports: Vec<Import>,
    paths: BTreeSet<Reference>,
    closure_name: Option<String>,
}

impl Reader {
    fn reference(&self, path: Vec<String>) -> Reference {
        Reference {
            inline_modules: self.inline_modules.clone(),
            path,
        }
    }

    fn import(&mut self, tree: &UseTree, mut path: Vec<String>) {
        let name = match tree {
            UseTree::Path(next) => {
                path.push(next.ident.to_string());
                return self.import(&next.tree, path);
            }
            UseTree::Group(group) => {
                return group
                    .items
                    .iter()
                    .for_each(|tree| self.import(tree, path.clone()));
            }
            UseTree::Glob(_) => None,
            UseTree::Name(item) if item.ident == "self" => path.last().cloned(),
            UseTree::Name(item) => {
                path.push(item.ident.to_string());
                path.last().cloned()
            }
            UseTree::Rename(item) => {
                if item.ident != "self" {
                    path.push(item.ident.to_string());
                }
                Some(item.rename.to_string())
            }
        };
        self.imports.push(Import {
            from: self.reference(path),
            name,
        });
    }

    fn tokens(&mut self, tokens: TokenStream) {
        if let Ok(expressions) = Punctuated::<Expr, Token![,]>::parse_terminated.parse2(tokens.clone()) {
            return expressions.iter().for_each(|e| self.visit_expr(e));
        }
        if let Ok(statements) = Block::parse_within.parse2(tokens.clone()) {
            return statements.iter().for_each(|s| self.visit_stmt(s));
        }
        let tokens: Vec<_> = tokens.into_iter().collect();
        let mut path: Vec<String> = Vec::new();
        let mut joined = false;
        for (index, token) in tokens.iter().enumerate() {
            match token {
                TokenTree::Ident(ident) => {
                    match ident.to_string().as_str() {
                        "if" | "while" | "for" | "loop" => self.functions.decide(1),
                        "match" => self.functions.decide(match_arms(&tokens[index + 1..])),
                        _ => {}
                    }
                    if !joined {
                        self.keep_path(&mut path);
                    }
                    path.push(ident.to_string());
                    joined = false;
                }
                TokenTree::Punct(punct) if punct.as_char() == ':' => {
                    joined = joined || punct.spacing() == Spacing::Joint;
                }
                TokenTree::Group(group) => {
                    joined = false;
                    self.tokens(group.stream());
                }
                _ => joined = false,
            }
        }
        self.keep_path(&mut path);
    }

    fn keep_path(&mut self, path: &mut Vec<String>) {
        if !path.is_empty() {
            let reference = self.reference(std::mem::take(path));
            self.paths.insert(reference);
        }
    }

    fn function(&mut self, name: String, body: impl FnOnce(&mut Self)) {
        self.functions.enter(name);
        body(self);
        self.functions.leave();
    }
}

fn arrows(tokens: &TokenStream) -> usize {
    let tokens: Vec<_> = tokens.clone().into_iter().collect();
    tokens
        .windows(2)
        .filter(|pair| punct(&pair[0], '=') && punct(&pair[1], '>'))
        .count()
}

fn punct(token: &TokenTree, c: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == c)
}

fn match_arms(tokens: &[TokenTree]) -> usize {
    tokens
        .iter()
        .find_map(|token| match token {
            TokenTree::Group(group) if group.delimiter() == Delimiter::Brace => Some(arrows(&group.stream())),
            _ => None,
        })
        .unwrap_or(0)
        .saturating_sub(1)
}

impl<'ast> Visit<'ast> for Reader {
    fn visit_item_mod(&mut self, item: &'ast syn::ItemMod) {
        if is_test(&item.attrs) {
            return;
        }
        let name = item.ident.to_string();
        self.inline_modules.push(name.clone());
        self.functions.enter_scope(name);
        visit::visit_item_mod(self, item);
        self.functions.leave_scope();
        self.inline_modules.pop();
    }

    fn visit_item_use(&mut self, item: &'ast syn::ItemUse) {
        if !is_test(&item.attrs) {
            self.import(&item.tree, Vec::new());
        }
    }

    fn visit_item_impl(&mut self, item: &'ast syn::ItemImpl) {
        if is_test(&item.attrs) {
            return;
        }
        let name = match &*item.self_ty {
            Type::Path(path) => path.path.segments.last().map(|s| s.ident.to_string()),
            _ => None,
        };
        self.functions
            .enter_scope(name.unwrap_or_else(|| "{impl}".to_owned()));
        visit::visit_item_impl(self, item);
        self.functions.leave_scope();
    }

    fn visit_item_trait(&mut self, item: &'ast syn::ItemTrait) {
        self.functions.enter_scope(item.ident.to_string());
        visit::visit_item_trait(self, item);
        self.functions.leave_scope();
    }

    fn visit_item_fn(&mut self, item: &'ast syn::ItemFn) {
        if !is_test(&item.attrs) {
            self.function(item.sig.ident.to_string(), |r| visit::visit_item_fn(r, item));
        }
    }

    fn visit_impl_item_fn(&mut self, item: &'ast syn::ImplItemFn) {
        if !is_test(&item.attrs) {
            self.function(item.sig.ident.to_string(), |r| {
                visit::visit_impl_item_fn(r, item);
            });
        }
    }

    fn visit_trait_item_fn(&mut self, item: &'ast syn::TraitItemFn) {
        self.function(item.sig.ident.to_string(), |r| {
            visit::visit_trait_item_fn(r, item)
        });
    }

    fn visit_local(&mut self, local: &'ast syn::Local) {
        self.functions
            .decide(local.init.iter().filter(|init| init.diverge.is_some()).count());
        let closure = local
            .init
            .as_ref()
            .is_some_and(|init| matches!(*init.expr, Expr::Closure(_)));
        if let (true, Pat::Ident(name)) = (closure, &local.pat) {
            self.closure_name = Some(name.ident.to_string());
        }
        visit::visit_local(self, local);
    }

    fn visit_expr_closure(&mut self, closure: &'ast syn::ExprClosure) {
        let name = self.closure_name.take().unwrap_or_else(|| "{closure}".to_owned());
        self.function(name, |r| visit::visit_expr_closure(r, closure));
    }

    fn visit_expr_if(&mut self, expression: &'ast syn::ExprIf) {
        self.functions.decide(1);
        visit::visit_expr_if(self, expression);
    }

    fn visit_expr_while(&mut self, expression: &'ast syn::ExprWhile) {
        self.functions.decide(1);
        visit::visit_expr_while(self, expression);
    }

    fn visit_expr_for_loop(&mut self, expression: &'ast syn::ExprForLoop) {
        self.functions.decide(1);
        visit::visit_expr_for_loop(self, expression);
    }

    fn visit_expr_loop(&mut self, expression: &'ast syn::ExprLoop) {
        self.functions.decide(1);
        visit::visit_expr_loop(self, expression);
    }

    fn visit_expr_match(&mut self, expression: &'ast syn::ExprMatch) {
        self.functions.decide(expression.arms.len().saturating_sub(1));
        visit::visit_expr_match(self, expression);
    }

    fn visit_pat_guard(&mut self, guard: &'ast syn::PatGuard) {
        self.functions.decide(1);
        visit::visit_pat_guard(self, guard);
    }

    fn visit_expr_binary(&mut self, expression: &'ast syn::ExprBinary) {
        if matches!(expression.op, BinOp::And(_) | BinOp::Or(_)) {
            self.functions.decide(1);
        }
        visit::visit_expr_binary(self, expression);
    }

    fn visit_item_macro(&mut self, item: &'ast syn::ItemMacro) {
        if !item.mac.path.is_ident("macro_rules") {
            visit::visit_item_macro(self, item);
        }
    }

    fn visit_macro(&mut self, mac: &'ast syn::Macro) {
        if mac.path.segments.last().is_some_and(|s| s.ident == "select") {
            self.functions.decide(arrows(&mac.tokens).saturating_sub(1));
        }
        self.visit_path(&mac.path);
        self.tokens(mac.tokens.clone());
    }

    fn visit_path(&mut self, path: &'ast syn::Path) {
        let segments = path.segments.iter().map(|s| s.ident.to_string()).collect();
        let reference = self.reference(segments);
        self.paths.insert(reference);
        visit::visit_path(self, path);
    }

    fn visit_vis_restricted(&mut self, _: &'ast syn::VisRestricted) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complexities(source: &str) -> Vec<(String, usize)> {
        let functions = read(source).unwrap().functions;
        functions.into_iter().map(|f| (f.name, f.complexity)).collect()
    }

    fn complexity(body: &str) -> usize {
        complexities(&format!("fn f() {{ {body} }}"))[0].1
    }

    #[test]
    fn each_decision_adds_one() {
        assert_eq!(complexity(""), 1);
        assert_eq!(complexity("if a && b || c {} else if d {}"), 5);
        assert_eq!(complexity("for x in y {} while z {} loop { break }"), 4);
        assert_eq!(complexity("let Some(x) = y else { return };"), 2);
        assert_eq!(complexity("match x { 1 => {} 2 if y => {} _ => {} }"), 4);
    }

    #[test]
    fn propagating_an_error_is_no_decision() {
        assert_eq!(complexity("a()?; b()?;"), 1);
    }

    #[test]
    fn code_in_macros_counts() {
        assert_eq!(complexity("assert!(a && b);"), 2);
        assert_eq!(
            complexity("tokio::select! { x = a() => { if x {} } () = b(), if c => return, }"),
            4
        );
        assert_eq!(
            complexity("tokio::select! { x = a() => match x { A => {}, B => {} }, y = b() => {}, }"),
            3
        );
    }

    #[test]
    fn closures_count_on_their_own() {
        let source = "impl T { fn f() { let g = |x| if x {}; h(|| ()); if y {} } }";
        let expected = [("T::f", 2), ("T::f::g", 2), ("T::f::{closure}", 1)];
        assert_eq!(
            complexities(source),
            expected.map(|(name, n)| (name.to_owned(), n))
        );
    }

    #[test]
    fn tests_are_left_out() {
        let source = r#"
            #[cfg(test)] mod a { fn f() {} }
            #[cfg(all(test, target_os = "linux"))] mod b { fn f() {} }
            #[tokio::test] async fn c() {}
            #[cfg(not(test))] fn kept() {}
            #[cfg(any(test, unix))] fn kept_too() {}
        "#;
        let names: Vec<_> = complexities(source).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, ["kept", "kept_too"]);
    }
}
