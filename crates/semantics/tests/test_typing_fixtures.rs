//! `RY_BLESS=1` accepts new output; `FIXTURE_FILTER=group__case` runs one case.

use {
    salsa::Setter,
    semantics::{
        AnalysisSettings, DataFiles, DocumentKind, ItemKind, ProjectFiles, RootDatabase,
        SourceFile,
        annotations::lower_annotation,
        diagnostics::{
            Applicability, Diagnostic, TypeRenderer, file_diagnostics, strict_diagnostics,
            top_level_diagnostics,
        },
        file_typing_mode,
        hir::Symbol,
        item_check, item_hir, item_spans, item_tree,
        metadata::{
            PackageMetadata, attached_union, normalized_imports, parse_description_dependencies,
            parse_description_package, parse_namespace, qualified_names, registered_s3_methods,
        },
        stubs::{
            StubSources, install_shipped_stubs, shipped_export_manifests, shipped_stub_sources,
            stub_library, stub_source_problems,
        },
        test_document_kind,
        testing::{assert_message_style, with_fixture_project, with_strict_fixture_project},
        top_level::{TopLevel, item_declared_pure, item_top_level},
    },
    std::{collections::BTreeMap, path::Path},
    syntax::{
        SyntaxKind,
        testing::{run_fixture_suite, split_files},
    },
};

fn render_case(
    source: &str,
    kind: DocumentKind,
    render: &dyn Fn(&RootDatabase, SourceFile) -> String,
) -> String {
    render_case_in(source, kind, false, render)
}

fn render_case_in(
    source: &str,
    kind: DocumentKind,
    strict: bool,
    render: &dyn Fn(&RootDatabase, SourceFile) -> String,
) -> String {
    let files: Vec<(Option<String>, String, DocumentKind)> = match split_files(source) {
        None => vec![(None, source.to_owned(), kind)],
        Some(files) => files
            .into_iter()
            .map(|(path, text)| {
                let kind = fixture_document_kind(&path);
                (Some(path), text, kind)
            })
            .collect(),
    };
    let inputs = files
        .iter()
        .map(|(_, text, kind)| (text.clone(), *kind))
        .collect();
    let render_all = |db: &RootDatabase, sources: &[SourceFile]| {
        let mut output = String::new();
        for ((path, _, _), file) in files.iter().zip(sources) {
            if let Some(path) = path {
                output.push_str(&format!("== {path}\n"));
            }
            output.push_str(&render(db, *file));
        }
        output
    };
    if strict {
        with_strict_fixture_project(inputs, render_all)
    } else {
        with_fixture_project(inputs, render_all)
    }
}

/// Classified by path as the hosts classify a project's files.
fn fixture_document_kind(path: &str) -> DocumentKind {
    if path.starts_with("R/") {
        DocumentKind::Package
    } else if let Some(file_name) = path
        .strip_prefix("tests/testthat/")
        .filter(|rest| !rest.contains('/'))
    {
        test_document_kind(file_name)
    } else {
        DocumentKind::Script
    }
}

/// The `#namespace `/`#description ` lines stay in the analyzed text, so ranges stay honest.
fn render_with_metadata(source: &str) -> String {
    let mut db = RootDatabase::default();
    install_shipped_stubs(&db);
    let file = SourceFile::new(&db, source.to_owned(), DocumentKind::Package);
    ProjectFiles::new(&db, vec![file]);
    install_metadata(&mut db, source, &[file]);
    render_file(&db, file)
}

fn has_metadata(source: &str) -> bool {
    source.lines().any(|line| {
        line.starts_with("#namespace ")
            || line.starts_with("#description ")
            || line.starts_with("#dataset ")
    })
}

/// Reads the package's NAMESPACE and DESCRIPTION from `#namespace `/`#description ` lines
/// anywhere in the case, and scans attach facts from the sources exactly as the hosts do.
fn install_metadata(db: &mut RootDatabase, source: &str, files: &[SourceFile]) {
    let mut namespace_source = String::new();
    let mut description_source = String::new();
    let mut datasets = Vec::new();
    for line in source.lines() {
        if let Some(rest) = line.strip_prefix("#dataset ") {
            datasets.push(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("#namespace ") {
            namespace_source.push_str(rest);
            namespace_source.push('\n');
        } else if let Some(rest) = line.strip_prefix("#description ") {
            description_source.push_str(rest);
            description_source.push('\n');
        }
    }
    let namespace_file = parse_namespace(&namespace_source);
    // A case without `#namespace ` lines has no `NAMESPACE`, so its own exports are unknowable.
    let qualified = qualified_names(
        (!namespace_source.is_empty()).then_some(&namespace_file),
        Some(datasets),
    );
    let s3_methods = registered_s3_methods(&namespace_file);
    let metadata = PackageMetadata::builder(
        normalized_imports(&namespace_file.imports),
        parse_description_dependencies(&description_source),
        Default::default(),
        parse_description_package(&description_source),
        namespace_file.native_symbols,
        qualified,
    )
    .s3_methods(s3_methods)
    .new(&*db);
    let attached = attached_union(&*db, files.iter().copied());
    if !attached.is_empty() {
        metadata.set_attached(db).to(attached);
    }
}

fn render_file(db: &RootDatabase, file: SourceFile) -> String {
    let mut output = String::new();
    for &item in item_tree(db, file) {
        let Some(check) = item_check(db, item) else {
            continue;
        };
        let mut renderer = TypeRenderer::default();
        let definition = matches!(*item.kind(db), ItemKind::Function | ItemKind::Value);
        if definition && let (Some(name), Some(scheme)) = (item.name(db), &check.scheme) {
            output.push_str(&format!("{name}: {}\n", renderer.render_scheme(db, scheme)));
        } else if let Some(root) = item_hir(db, item).as_ref().and_then(|module| module.root)
            && let Some(&ty) = check.editor().expression_types.get(&root)
        {
            output.push_str(&renderer.render(db, ty));
            output.push('\n');
        }
    }
    render_diagnostics(&mut output, &file_diagnostics(db, file), false);
    output
}

/// `fixes` also renders each finding's fix, which strict mode's findings are checked with.
fn render_diagnostics(output: &mut String, diagnostics: &[Diagnostic], fixes: bool) {
    for diagnostic in diagnostics {
        assert_message_style(&diagnostic.message);
        output.push_str(&format!(
            "{}..{} {}[{}] {}\n",
            u32::from(diagnostic.range.start()),
            u32::from(diagnostic.range.end()),
            format!("{:?}", diagnostic.severity).to_lowercase(),
            diagnostic.code,
            diagnostic.message
        ));
        for related in &diagnostic.related {
            assert_message_style(&related.message);
            output.push_str(&format!(
                "  = {}..{} {}\n",
                u32::from(related.range.start()),
                u32::from(related.range.end()),
                related.message
            ));
        }
        if let Some(fix) = diagnostic.fix.as_ref().filter(|_| fixes) {
            let applicability = match fix.applicability {
                Applicability::Safe => "safe",
                Applicability::Unsafe => "unsafe",
            };
            output.push_str(&format!(
                "  {applicability} fix {}..{} {:?}\n",
                u32::from(fix.range.start()),
                u32::from(fix.range.end()),
                fix.replacement
            ));
        }
    }
}

#[test]
fn typing_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/typing");
    run_fixture_suite(&suite, &|source| {
        render_case(source, DocumentKind::Package, &render_file)
    });
}

#[test]
fn typing_import_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/typing-imports");
    run_fixture_suite(&suite, &render_with_metadata);
}

#[test]
fn typing_script_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/typing-scripts");
    run_fixture_suite(&suite, &|source| {
        render_case(source, DocumentKind::Script, &render_file)
    });
}

/// A case with `#namespace `/`#description ` lines gets a fresh database, because the package
/// metadata is a singleton input the shared fixture database must not keep.
fn render_with_strict(source: &str) -> String {
    if !has_metadata(source) {
        return render_case_in(source, DocumentKind::Package, true, &render_strict_file);
    }
    let files =
        split_files(source).unwrap_or_else(|| vec![("R/main.R".to_owned(), source.to_owned())]);
    let mut db = RootDatabase::default();
    install_shipped_stubs(&db);
    let sources: Vec<SourceFile> = files
        .iter()
        .map(|(path, text)| SourceFile::new(&db, text.clone(), fixture_document_kind(path)))
        .collect();
    ProjectFiles::new(&db, sources.clone());
    install_metadata(&mut db, source, &sources);
    let mut output = String::new();
    for ((path, _), file) in files.iter().zip(&sources) {
        output.push_str(&format!("== {path}\n"));
        output.push_str(&render_strict_file(&db, *file));
    }
    output
}

fn render_strict_file(db: &RootDatabase, file: SourceFile) -> String {
    let mut output = String::new();
    if let Some(mode) = file_typing_mode(db, file) {
        output.push_str(&format!("typing mode: {mode:?}\n"));
    }
    output.push_str(&render_file(db, file));
    render_diagnostics(&mut output, &strict_diagnostics(db, file), true);
    output
}

/// A case is one script or several `#~~~~ path` files. A file whose path does not end in `.R`
/// is a data file, sniffed exactly as the hosts sniff a project's `.csv` files, and each case
/// gets a fresh database because the data-file and metadata inputs are singletons. A file with
/// a `# typing: strict` comment also renders its strict-mode findings.
fn render_with_data_files(source: &str) -> String {
    let files =
        split_files(source).unwrap_or_else(|| vec![("main.R".to_owned(), source.to_owned())]);
    let mut db = RootDatabase::default();
    install_shipped_stubs(&db);
    let mut layouts = BTreeMap::new();
    let mut sources = Vec::new();
    for (path, text) in &files {
        if path.ends_with(".R") {
            sources.push((
                path,
                SourceFile::new(&db, text.clone(), DocumentKind::Script),
            ));
        } else {
            layouts.insert(path.clone(), sniff::sniff_head(text.as_bytes()));
        }
    }
    DataFiles::new(&db, layouts);
    ProjectFiles::new(&db, sources.iter().map(|(_, file)| *file).collect());
    let attached = attached_union(&db, sources.iter().map(|(_, file)| *file));
    let metadata = PackageMetadata::new(
        &db,
        Vec::new(),
        Default::default(),
        Default::default(),
        None,
        Default::default(),
        None,
    );
    metadata.set_attached(&mut db).to(attached);
    let mut output = String::new();
    for (path, file) in &sources {
        if sources.len() > 1 {
            output.push_str(&format!("== {path}\n"));
        }
        output.push_str(&render_file(&db, *file));
        render_diagnostics(&mut output, &strict_diagnostics(&db, *file), true);
    }
    output
}

#[test]
fn typing_table_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/typing-tables");
    run_fixture_suite(&suite, &render_with_data_files);
}

#[test]
fn typing_strict_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/typing-strict");
    run_fixture_suite(&suite, &render_with_strict);
}

/// Each top-level statement's first line, how it behaves when the package loads, and whether
/// it declares a pure function, then the top-level errors alone, so typing findings stay out.
fn render_top_level(db: &RootDatabase, file: SourceFile) -> String {
    let text = file.text(db);
    let mut output = String::new();
    for span in item_spans(db, file) {
        let line = text[span.range].lines().next().unwrap_or_default();
        let behavior = match item_top_level(db, span.item) {
            TopLevel::Definition => "definition",
            TopLevel::Constant => "constant",
            TopLevel::Generator => "generator",
            TopLevel::Effect { .. } => "effect",
        };
        let pure = if item_declared_pure(db, span.item) {
            " (pure)"
        } else {
            ""
        };
        output.push_str(&format!("{behavior}{pure}: {line}\n"));
    }
    render_diagnostics(&mut output, &top_level_diagnostics(db, file), false);
    output
}

/// A fresh database per case, with the packages the files attach made active, so a
/// conditional stub such as memoise's joins resolution as it does in a real project. A
/// `stubs/<namespace>.Rtypes` file declares that namespace after the shipped stubs.
fn render_top_level_case(source: &str) -> String {
    let files =
        split_files(source).unwrap_or_else(|| vec![("R/main.R".to_owned(), source.to_owned())]);
    let mut db = RootDatabase::default();
    let (stub_files, files): (Vec<_>, Vec<_>) = files
        .into_iter()
        .partition(|(path, _)| path.starts_with("stubs/") && path.ends_with(".Rtypes"));
    let mut stub_sources = shipped_stub_sources();
    stub_sources.extend(stub_files.into_iter().map(|(path, text)| {
        let namespace = path["stubs/".len()..path.len() - ".Rtypes".len()].to_owned();
        (namespace, text)
    }));
    StubSources::new(&db, stub_sources, shipped_export_manifests());
    let sources: Vec<(String, SourceFile)> = files
        .into_iter()
        .map(|(path, text)| {
            let kind = fixture_document_kind(&path);
            (path, SourceFile::new(&db, text, kind))
        })
        .collect();
    ProjectFiles::new(&db, sources.iter().map(|(_, file)| *file).collect());
    let metadata = PackageMetadata::new(
        &db,
        Vec::new(),
        Default::default(),
        Default::default(),
        None,
        Default::default(),
        None,
    );
    let attached = attached_union(&db, sources.iter().map(|(_, file)| *file));
    metadata.set_attached(&mut db).to(attached);
    let mut output = String::new();
    for (path, file) in &sources {
        output.push_str(&format!("== {path}\n"));
        output.push_str(&render_top_level(&db, *file));
    }
    output
}

#[test]
fn top_level_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/top-level");
    run_fixture_suite(&suite, &render_top_level_case);
}

/// A fresh database, because the shared fixture database keeps its settings input.
fn render_with_inline_annotations_off(source: &str) -> String {
    let db = RootDatabase::default();
    install_shipped_stubs(&db);
    AnalysisSettings::new(&db, false, true, true);
    let file = SourceFile::new(&db, source.to_owned(), DocumentKind::Package);
    ProjectFiles::new(&db, vec![file]);
    render_file(&db, file)
}

#[test]
fn typing_inline_off_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/typing-inline-off");
    run_fixture_suite(&suite, &render_with_inline_annotations_off);
}

fn render_stub_source(source: &str) -> String {
    let db = RootDatabase::default();
    let sources = StubSources::new(&db, vec![("base".to_owned(), source.to_owned())], vec![]);
    let library = stub_library(&db, sources);
    let mut names: Vec<(Symbol, _)> = library
        .declarations
        .iter()
        .map(|(name, declaration)| (name, declaration.range.start()))
        .collect();
    names.sort_by_key(|(_, start)| *start);
    let mut nominals: Vec<Symbol> = library.nominals.iter().collect();
    nominals.sort();
    let mut output = String::new();
    for nominal in nominals {
        output.push_str(&format!("@type {nominal}\n"));
    }
    for (name, _) in names {
        for scheme in library.schemes.get(name).into_iter().flatten() {
            let rendered = TypeRenderer::default().render_scheme(&db, scheme);
            let pure = match library
                .pure_by_namespace
                .get("base")
                .and_then(|names| names.get(name))
            {
                Some(callbacks) if callbacks.is_empty() => "@pure ".to_owned(),
                Some(callbacks) => format!("@pure({}) ", callbacks.join(", ")),
                None => String::new(),
            };
            let masked = if library.masked.contains_key(name) {
                "@masked "
            } else {
                ""
            };
            let opaque = library
                .opaque
                .get(name)
                .map(|parameters| format!("@opaque({}) ", parameters.join(", ")))
                .unwrap_or_default();
            output.push_str(&format!("{name} : {pure}{masked}{opaque}{rendered}\n"));
        }
    }
    for problem in stub_source_problems(&db, source) {
        output.push_str(&format!("line {}: {}\n", problem.line, problem.message));
    }
    output
}

#[test]
fn stub_source_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/stubs");
    run_fixture_suite(&suite, &render_stub_source);
}

/// Each case line becomes one line of a single `#:` block.
fn render_annotation_block(source: &str) -> String {
    let text: String = source.lines().map(|line| format!("#: {line}\n")).collect();
    let db = RootDatabase::default();
    let parse = syntax::parse(&format!("{text}x <- NULL\n"));
    let Some(node) = parse
        .syntax_node()
        .descendants()
        .find(|node| node.kind() == SyntaxKind::ANNOTATION)
    else {
        return "no annotation".to_owned();
    };
    let annotation = lower_annotation(&db, &node);
    let mut renderer = TypeRenderer::default();
    let mut output = String::new();
    if let Some(declared) = &annotation.declared {
        let kind = match (annotation.trusted, annotation.if_unknown) {
            (true, _) => "trust ",
            (_, true) => "if-unknown ",
            _ => "",
        };
        output.push_str(&format!(
            "{kind}{}\n",
            renderer.render_scheme(&db, declared)
        ));
    }
    if let Some((name, arguments, _)) = &annotation.new_nominal {
        let arguments: Vec<String> = arguments
            .iter()
            .map(|ty| renderer.render(&db, *ty))
            .collect();
        let arguments = if arguments.is_empty() {
            String::new()
        } else {
            format!("<{}>", arguments.join(", "))
        };
        output.push_str(&format!("new {}{arguments}\n", name.text(&db)));
    }
    for definition in &annotation.definitions {
        let parameters: Vec<&str> = definition
            .parameters
            .iter()
            .map(|name| name.text(&db))
            .collect();
        let parameters = if parameters.is_empty() {
            String::new()
        } else {
            format!("<{}>", parameters.join(", "))
        };
        output.push_str(&format!(
            "{} {}{parameters} = {}\n",
            if definition.alias { "alias" } else { "type" },
            definition.name.text(&db),
            renderer.render(&db, definition.body)
        ));
    }
    for error in parse.errors() {
        output.push_str(&format!("syntax error: {}\n", error.message));
    }
    for (message, _) in annotation.errors.iter().chain(&annotation.typing_errors) {
        output.push_str(&format!("error: {message}\n"));
    }
    output
}

#[test]
fn annotation_fixtures() {
    let suite = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/annotations");
    run_fixture_suite(&suite, &render_annotation_block);
}
