use crate::{
    function::{Function, Functions},
    graph::Graph,
};
use anyhow::{Context, Result, bail};
use oxc::{
    allocator::Allocator,
    ast::ast::{
        ArrowFunctionExpression, AssignmentExpression, BindingPattern, CatchClause, Class,
        ConditionalExpression, DoWhileStatement, ExportAllDeclaration, ExportFromDeclaration, Expression,
        ForInStatement, ForOfStatement, ForStatement, IfStatement, ImportDeclaration, LogicalExpression,
        MethodDefinition, ObjectMethodProperty, ObjectProperty, PropertyDefinition, PropertyKey,
        StringLiteral, SwitchCase, VariableDeclarator, WhileStatement,
    },
    ast_visit::{Visit, walk},
    parser::Parser,
    span::SourceType,
    syntax::{
        operator::{AssignmentOperator, LogicalOperator},
        scope::ScopeFlags,
    },
};
use std::collections::BTreeMap;

pub struct Source {
    pub functions: Vec<Function>,
    imports: Vec<String>,
}

pub fn read(source: &str) -> Result<Source> {
    let allocator = Allocator::default();
    let parsed = Parser::new(&allocator, source, SourceType::ts()).parse();
    if let Some(problem) = parsed.diagnostics.into_iter().next() {
        bail!("{problem}");
    }
    let mut reader = Reader::default();
    reader.visit_program(&parsed.program);
    Ok(Source {
        functions: reader.functions.finish(),
        imports: reader.imports,
    })
}

pub fn dependencies(sources: &BTreeMap<String, Source>) -> Result<Graph> {
    let mut graph = Graph::default();
    for (file, source) in sources {
        graph.add_module(file);
        for import in source.imports.iter().filter(|import| import.starts_with('.')) {
            let target = target(file, import);
            let found = [format!("{target}.ts"), format!("{target}/index.ts")]
                .into_iter()
                .find(|candidate| sources.contains_key(candidate))
                .with_context(|| format!("{file} imports {import}, which is not a module"))?;
            graph.add_dependency(file, &found);
        }
    }
    Ok(graph)
}

fn target(file: &str, import: &str) -> String {
    let mut path: Vec<_> = file.split('/').collect();
    path.pop();
    for part in import.split('/') {
        match part {
            "." => {}
            ".." => drop(path.pop()),
            part => path.push(part),
        }
    }
    let target = path.join("/");
    target.strip_suffix(".js").unwrap_or(&target).to_owned()
}

#[derive(Default)]
struct Reader {
    functions: Functions,
    next_name: Option<String>,
    imports: Vec<String>,
}

impl Reader {
    fn function(&mut self, name: Option<String>, body: impl FnOnce(&mut Self)) {
        let name = self
            .next_name
            .take()
            .or(name)
            .unwrap_or_else(|| "{function}".to_owned());
        self.functions.enter(name);
        body(self);
        self.functions.leave();
    }

    fn import(&mut self, source: &StringLiteral) {
        self.imports.extend(source.value.as_str().map(str::to_owned));
    }

    fn name_function(&mut self, name: Option<String>, value: Option<&Expression>) {
        use Expression::{ArrowFunctionExpression, FunctionExpression};
        if matches!(value, Some(ArrowFunctionExpression(_) | FunctionExpression(_))) {
            self.next_name = name;
        }
    }
}

fn key_name(key: &PropertyKey) -> Option<String> {
    match key {
        PropertyKey::PrivateIdentifier(private) => Some(format!("#{}", private.name)),
        key => key.static_name().map(|name| name.display().to_string()),
    }
}

impl<'a> Visit<'a> for Reader {
    fn visit_import_declaration(&mut self, it: &ImportDeclaration<'a>) {
        self.import(&it.source);
    }

    fn visit_export_all_declaration(&mut self, it: &ExportAllDeclaration<'a>) {
        self.import(&it.source);
    }

    fn visit_export_from_declaration(&mut self, it: &ExportFromDeclaration<'a>) {
        self.import(&it.source);
    }

    fn visit_class(&mut self, it: &Class<'a>) {
        self.functions
            .enter_scope(it.name().map_or("{class}".to_owned(), |name| name.to_string()));
        walk::walk_class(self, it);
        self.functions.leave_scope();
    }

    fn visit_variable_declarator(&mut self, it: &VariableDeclarator<'a>) {
        if let BindingPattern::BindingIdentifier(id) = &it.id {
            self.name_function(Some(id.name.to_string()), it.init.as_ref());
        }
        walk::walk_variable_declarator(self, it);
    }

    fn visit_object_property(&mut self, it: &ObjectProperty<'a>) {
        self.name_function(key_name(&it.key), Some(&it.value));
        walk::walk_object_property(self, it);
    }

    fn visit_object_method_property(&mut self, it: &ObjectMethodProperty<'a>) {
        self.next_name = key_name(&it.key);
        walk::walk_object_method_property(self, it);
    }

    fn visit_property_definition(&mut self, it: &PropertyDefinition<'a>) {
        self.name_function(key_name(&it.key), it.value.as_ref());
        walk::walk_property_definition(self, it);
    }

    fn visit_method_definition(&mut self, it: &MethodDefinition<'a>) {
        self.next_name = key_name(&it.key);
        walk::walk_method_definition(self, it);
    }

    fn visit_function(&mut self, it: &oxc::ast::ast::Function<'a>, flags: ScopeFlags) {
        let name = it.name().map(|name| name.to_string());
        self.function(name, |r| walk::walk_function(r, it, flags));
    }

    fn visit_arrow_function_expression(&mut self, it: &ArrowFunctionExpression<'a>) {
        self.function(None, |r| walk::walk_arrow_function_expression(r, it));
    }

    fn visit_if_statement(&mut self, it: &IfStatement<'a>) {
        self.functions.decide(1);
        walk::walk_if_statement(self, it);
    }

    fn visit_conditional_expression(&mut self, it: &ConditionalExpression<'a>) {
        self.functions.decide(1);
        walk::walk_conditional_expression(self, it);
    }

    fn visit_assignment_expression(&mut self, it: &AssignmentExpression<'a>) {
        if matches!(
            it.operator,
            AssignmentOperator::LogicalOr | AssignmentOperator::LogicalAnd
        ) {
            self.functions.decide(1);
        }
        walk::walk_assignment_expression(self, it);
    }

    fn visit_logical_expression(&mut self, it: &LogicalExpression<'a>) {
        if it.operator != LogicalOperator::Coalesce {
            self.functions.decide(1);
        }
        walk::walk_logical_expression(self, it);
    }

    fn visit_switch_case(&mut self, it: &SwitchCase<'a>) {
        self.functions.decide(it.test.iter().count());
        walk::walk_switch_case(self, it);
    }

    fn visit_catch_clause(&mut self, it: &CatchClause<'a>) {
        self.functions.decide(1);
        walk::walk_catch_clause(self, it);
    }

    fn visit_for_statement(&mut self, it: &ForStatement<'a>) {
        self.functions.decide(1);
        walk::walk_for_statement(self, it);
    }

    fn visit_for_in_statement(&mut self, it: &ForInStatement<'a>) {
        self.functions.decide(1);
        walk::walk_for_in_statement(self, it);
    }

    fn visit_for_of_statement(&mut self, it: &ForOfStatement<'a>) {
        self.functions.decide(1);
        walk::walk_for_of_statement(self, it);
    }

    fn visit_while_statement(&mut self, it: &WhileStatement<'a>) {
        self.functions.decide(1);
        walk::walk_while_statement(self, it);
    }

    fn visit_do_while_statement(&mut self, it: &DoWhileStatement<'a>) {
        self.functions.decide(1);
        walk::walk_do_while_statement(self, it);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn complexities(source: &str) -> Vec<(String, usize)> {
        let functions = read(source).unwrap().functions;
        functions.into_iter().map(|f| (f.name, f.complexity)).collect()
    }

    #[test]
    fn each_decision_adds_one() {
        let complexity = |body: &str| complexities(&format!("function f() {{ {body} }}"))[0].1;
        assert_eq!(complexity(""), 1);
        assert_eq!(complexity("if (a && b || c) {} else if (d) {}"), 5);
        assert_eq!(complexity("for (;;) {} for (const x of y) {} while (z) {}"), 4);
        assert_eq!(complexity("switch (x) { case 1: case 2: break; default: }"), 3);
        assert_eq!(complexity("try {} catch {} return a ? b : c;"), 3);
        assert_eq!(complexity("return a?.b ?? c;"), 1);
        assert_eq!(complexity("a ||= b; c &&= d; e ??= f;"), 3);
    }

    #[test]
    fn functions_are_named_after_what_holds_them() {
        let source = "class C { #m() { if (a) {} } p = () => 1; } const g = () => h({ run() {} }, () => 1);";
        let expected = [
            ("C::#m", 2),
            ("C::p", 1),
            ("g", 1),
            ("g::run", 1),
            ("g::{function}", 1),
        ];
        assert_eq!(
            complexities(source),
            expected.map(|(name, n)| (name.to_owned(), n))
        );
    }

    #[test]
    fn relative_imports_are_dependencies() {
        let files = [
            (
                "plugins/a/index.ts",
                "import { definePlugin } from \"@rholet/sdk\"; import type { B } from \"./b.js\";",
            ),
            ("plugins/a/b.ts", "export * from \"../a\";"),
        ];
        let sources = files.map(|(file, source)| (file.to_owned(), read(source).unwrap()));
        let graph = dependencies(&sources.into()).unwrap();
        assert_eq!(
            graph.dependencies("plugins/a/index.ts").collect::<Vec<_>>(),
            ["plugins/a/b.ts"]
        );
        assert_eq!(
            graph.dependencies("plugins/a/b.ts").collect::<Vec<_>>(),
            ["plugins/a/index.ts"]
        );
    }
}
