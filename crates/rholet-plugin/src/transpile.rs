use anyhow::{Result, bail};
use oxc::{
    allocator::Allocator,
    codegen::Codegen,
    diagnostics::OxcDiagnostic,
    parser::Parser,
    semantic::SemanticBuilder,
    span::SourceType,
    transformer::{TransformOptions, Transformer},
};
use std::path::Path;

pub fn transpile(path: &Path, source: &str) -> Result<String> {
    let check = |diagnostics: Vec<OxcDiagnostic>| match diagnostics.is_empty() {
        true => Ok(()),
        false => {
            let rendered: Vec<_> = diagnostics
                .into_iter()
                .map(|d| d.render_with_source_code(source.to_owned()).to_string())
                .collect();
            bail!("{}: {}", path.display(), rendered.join("\n"))
        }
    };
    let allocator = Allocator::default();
    let source_type = SourceType::from_path(path).unwrap_or_else(|_| SourceType::ts());
    let parsed = Parser::new(&allocator, source, source_type).parse();
    check(parsed.diagnostics.into_iter().collect())?;
    let mut program = parsed.program;
    let semantic = SemanticBuilder::new().with_enum_eval(true).build(&program);
    check(semantic.diagnostics.into_iter().collect())?;
    let options = TransformOptions::default();
    let transformed = Transformer::new(&allocator, path, &options)
        .build_with_scoping(semantic.semantic.into_scoping(), &mut program);
    check(transformed.diagnostics.into_iter().collect())?;
    Ok(Codegen::new().build(&program).code)
}
