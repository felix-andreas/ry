//! Every feature is a pure read of the database at a byte offset; UTF-16 and protocol concerns
//! live in the server. Per-item query results carry item-relative ranges, while this API speaks
//! file-absolute offsets (`semantics::item_node` anchors an item).

pub use syntax::highlight::SemanticClass;
use {
    bumpalo::Bump,
    semantics::{
        Db, DocumentKind, Item, ItemKind, ProjectFiles, SourceFile, TypeDefinitions,
        annotations::{definition_keyword, statement_inline_site, type_definition_keyword},
        check::{ArgumentShape, ArgumentTarget, CalleeTarget, ItemCheck, argument_targets},
        diagnostics::{Applicability, Diagnostic, TypeRenderer, applicable_fixes},
        file_type_definitions, global_scheme,
        hir::{
            Argument, AssignSpelling, BinaryOperator, ExprId, ExpressionKind, LiteralKind, Module,
            NameSite, PatId, PatternKind, Symbol, UnaryOperator, destructure_leaves,
        },
        infer::apply_definition,
        inline_annotations_enabled, item_annotation_syntax, item_annotations, item_check, item_hir,
        item_name_range, item_naming, item_node, item_spans, item_tree,
        metadata::{PackageMetadata, is_own_package},
        naming::{BindingId, BindingInfo, BindingKind, CopySource, ItemNaming, dot_dot_variable},
        package_definitions, project_global_names, project_type_definitions, reaching_writer,
        stubs::{
            NATIVE_NAMESPACES, StubSources, declaring_namespace, exporting_namespaces,
            outside_prelude, stub_declaration, stub_type_declaration, stubs,
        },
        types::{
            Atomic, Binder, Constraint, FunctionType, Name, Parameter, RecordField, Ty, TyKind,
            TypeScheme, contains_inference_var, contains_rigid, union_of, unknown,
        },
    },
    std::{
        cmp::Reverse,
        collections::{BTreeSet, HashMap, HashSet},
        iter::once,
        mem,
        sync::Arc,
    },
    syntax::{
        SyntaxElement,
        SyntaxKind::{self, *},
        SyntaxNode, SyntaxToken, TextRange, TextSize, TokenAtOffset,
        annotation::{argument_value, attached_annotation, block_refusal, is_definition_keyword},
        ast::{BinaryExpr, name_text},
        highlight::{
            classify_r_name, classify_ry_token, classify_type_token, is_tag_node, tag_node_of,
        },
        is_inline_annotation, is_syntactic_name,
        kind::KEYWORDS,
        lex, raw_string_content, written_name,
    },
};

mod fields;
mod refactor;
pub use refactor::refactors;
mod migrate;
pub mod testing;

pub use migrate::{DataTableRewrite, apply_data_table_rewrites, data_table_rewrites};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hover {
    pub range: TextRange,
    pub lines: Vec<String>,
    pub definition: Option<HoverDefinition>,
}

impl Hover {
    fn line(range: TextRange, line: impl Into<String>) -> Self {
        Self {
            range,
            lines: vec![line.into()],
            definition: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HoverDefinition {
    /// `maybe_undefined` marks reads not dominated by a write.
    Local {
        target: NavigationTarget,
        maybe_undefined: bool,
    },
    /// The name's winning project top-level definition.
    Global { target: NavigationTarget },
    Stub {
        namespace: String,
        overloads: usize,
        declaration: Option<StubTarget>,
        /// The declaration's `#'` lines, as Markdown.
        documentation: Option<String>,
    },
    /// The host renders the package's help page for the name.
    Package(PackageTarget),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DebugSection {
    pub title: &'static str,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NavigationTarget {
    pub file: SourceFile,
    pub range: TextRange,
}

/// Stub sources are not project files: the host maps `source_index` to a file on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DefinitionTarget {
    Project(NavigationTarget),
    Stub(StubTarget),
    Package(PackageTarget),
}

/// A name that neither the project nor a stub declares, so only an installed package can
/// define it. Analysis never reads the library: the host looks the name up in the first of
/// `packages` whose namespace binds it, lazily, when a request needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageTarget {
    /// In R's lookup order for the reference: the qualifier of `pkg::name`, or for a bare name
    /// its `importFrom` sources, then `import`ed and attached packages, then the default search
    /// path.
    pub packages: Vec<String>,
    pub name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StubTarget {
    pub source_index: usize,
    pub range: TextRange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Occurrence {
    pub file: SourceFile,
    pub range: TextRange,
    pub is_declaration: bool,
}

/// A name only an installed package defines hovers with that package's help page, which the
/// host renders, whether or not the checker knows its type.
pub fn hover(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<Hover> {
    let typed = typed_hover(db, files, file, offset);
    if typed
        .as_ref()
        .is_some_and(|hover| hover.definition.is_some())
    {
        return typed;
    }
    // A field a library function returns is documented on that function.
    if let Some(position) = position_in_item(db, file, offset)
        && let Some(producers) =
            fields::field_producers(db, files, position.item, position.relative)
    {
        let mut field_hover = typed?;
        field_hover.definition = producers.iter().find_map(|producer| {
            hover(db, files, producer.file, producer.range.start())?.definition
        });
        return Some(field_hover);
    }
    let package = match target_at(db, files, file, offset) {
        Some(Target::Package(target)) => target,
        Some(Target::StubGlobal(name)) if stub_target(db, &name).is_none() => {
            library_target(db, name)
        }
        _ => return typed,
    };
    let mut hover = typed
        .unwrap_or_else(|| Hover::line(name_range_at(file.text(db), offset), package.name.clone()));
    // The help page says more than an `Unknown` type does.
    let unknown = format!("{}: Unknown", package.name);
    if hover
        .lines
        .iter()
        .all(|line| line == "Unknown" || *line == unknown)
    {
        hover.lines = vec![package.name.clone()];
    }
    hover.definition = Some(HoverDefinition::Package(package));
    Some(hover)
}

/// The R name around `offset`, backticks excluded.
fn name_range_at(text: &str, offset: TextSize) -> TextRange {
    let is_name_character =
        |character: char| character.is_alphanumeric() || character == '.' || character == '_';
    let at = usize::from(offset).min(text.len());
    let start = text[..at]
        .rfind(|character| !is_name_character(character))
        .map_or(0, |found| found + 1);
    let end = text[at..]
        .find(|character| !is_name_character(character))
        .map_or(text.len(), |found| at + found);
    TextRange::new(TextSize::from(start as u32), TextSize::from(end as u32))
}

fn typed_hover(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<Hover> {
    if let Some(cursor) = type_parameter_at(db, file, offset) {
        return Some(Hover::line(
            cursor.range,
            format!("type parameter {}", cursor.name),
        ));
    }
    if let Some(cursor) = annotation_type_at(db, file, offset) {
        return Some(annotation_type_hover(db, files, file, &cursor));
    }
    if let Some(hover) = annotation_definition_hover(db, files, file, offset) {
        return Some(hover);
    }

    let position = position_in_item(db, file, offset)?;
    let check = item_check(db, position.item)?;
    let hir = item_hir(db, position.item).as_ref()?;
    if let Some(member) = member_at(db, file, hir, check, position.relative) {
        let mut renderer = TypeRenderer::default();
        let line = match &member.label {
            Some(name) => format!("{name}: {}", renderer.render(db, member.ty)),
            None => renderer.render(db, member.ty),
        };
        return Some(Hover::line(member.range + position.item_offset, line));
    }
    // An argument name is no expression; it shows the parameter it fills, as signature help
    // renders it, rather than widening to the whole call. A callee with no known signature,
    // such as `list` or a function taking `...`, leaves the value the name labels.
    if let Some(argument) = named_argument_at(hir, position.relative) {
        let line = filled_parameter(db, file, offset, argument.name).unwrap_or_else(|| {
            match argument
                .value
                .and_then(|value| check.editor().expression_types.get(&value))
            {
                Some(ty) => format!(
                    "{}: {}",
                    argument.name,
                    TypeRenderer::default().render(db, without_impossible_vectors(db, *ty))
                ),
                None => argument.name.to_string(),
            }
        });
        return Some(Hover::line(argument.range + position.item_offset, line));
    }
    // A callee the checker types through a special rule (`c`, `lapply`) or an overload it could
    // not settle records no type of its own; its declared signature still says what it takes,
    // which beats widening to the call's result. `pkg::name` as a call head behaves likewise.
    if let Some(innermost) = position.expression_at()
        && check.editor().expression_types.get(&innermost).is_none()
    {
        let fallback = match &hir.kind(innermost) {
            ExpressionKind::NameRef(name)
                if item_naming(db, position.item)
                    .as_ref()
                    .is_some_and(|naming| naming.non_locals.contains_key(&innermost)) =>
            {
                // With neither a project nor a stub declaration, the caller attaches the
                // installed package's documentation instead.
                Some((
                    *name,
                    referenced_scheme(db, files, name, (position.item, check), innermost),
                ))
            }
            ExpressionKind::Namespace {
                package: Some(package),
                name: Some(name),
                ..
            } => Some((
                *name,
                declaring_namespace(db, name)
                    .filter(|namespace| *namespace == package.as_str())
                    .and_then(|_| stubs(db)?.schemes.get(name.as_str())?.last().cloned()),
            )),
            _ => None,
        };
        if let Some((name, scheme)) = fallback {
            let (lines, definition) = match scheme {
                Some(mut scheme) => {
                    scheme.body = without_impossible_vectors(db, scheme.body);
                    (
                        hover_lines(db, &name, &scheme, &[]),
                        hover_definition(db, files, position.item, innermost),
                    )
                }
                None => (vec![name.to_string()], None),
            };
            return Some(Hover {
                range: trim_trailing_trivia(
                    file.text(db),
                    hir.range(innermost) + position.item_offset,
                ),
                lines,
                definition,
            });
        }
    }
    let naming = item_naming(db, position.item).as_ref();
    // A block another function evaluates is not checked, so a name it assigns has no type; the
    // hover is about that name all the same, as the hover at its uses is.
    let unchecked_name = position.expression_at().filter(|innermost| {
        matches!(hir.kind(*innermost), ExpressionKind::NameRef(_))
            && naming.is_some_and(|naming| naming.resolutions.contains_key(innermost))
            && check.editor().expression_types.get(innermost).is_none()
    });
    // Write targets and operators record no type, so the hover widens to the enclosing typed
    // expression.
    let (expression, ty) = match unchecked_name {
        Some(name) => (name, unknown(db)),
        None => position
            .expressions_at()
            .into_iter()
            .find_map(|id| check.editor().expression_types.get(&id).map(|ty| (id, *ty)))?,
    };
    // The string of `setGeneric("show", ...)` is the token that declares the item.
    let names_item = matches!(
        hir.kind(expression),
        ExpressionKind::Literal(LiteralKind::String(_))
    ) && item_name_range(db, position.item)
        .is_some_and(|range| (hir.range(expression) + position.item_offset).contains_range(range));
    // The string of `assign("x", v)` declares `x`, whose value the checker does not track, and so
    // does the one of a `setGeneric("x", ...)` that runs inside a function.
    let writes_at_run_time = !names_item
        && matches!(
            hir.kind(expression),
            ExpressionKind::Literal(LiteralKind::String(_))
        )
        && (naming.is_some_and(|naming| {
            naming.extras().run_time_writes.keys().any(|&call| {
                matches!(hir.kind(call), ExpressionKind::Call { arguments, .. }
                    if hir[*arguments].first().and_then(|argument| argument.value) == Some(expression))
            })
        }) || s4_occurrences_in(db, file).iter().any(|occurrence| {
            occurrence.kind == S4Kind::Generic
                && occurrence.is_declaration
                && (hir.range(expression) + position.item_offset).contains_range(occurrence.range)
        }));
    let ty = if writes_at_run_time {
        unknown(db)
    } else {
        without_impossible_vectors(db, ty)
    };
    let variable = match hir.kind(expression) {
        ExpressionKind::NameRef(name) => Some(name.as_str()),
        // `"x" <- 1` binds `x`, so the string is the variable's name there.
        ExpressionKind::Literal(LiteralKind::String(text))
            if names_item
                || writes_at_run_time
                || naming.is_some_and(|naming| {
                    naming.resolutions.contains_key(&expression)
                        || naming.non_locals.contains_key(&expression)
                }) =>
        {
            Some(&hir[*text])
        }
        _ => None,
    };
    let (lines, definition) = match (variable, &hir.kind(expression)) {
        (Some(name), _) => {
            // The item's own top-level name renders the exported scheme, not the initializer's
            // type: `#: @new` brands the scheme even when the initializer is `Unknown`. Only the
            // name the item assigns does: in `m$amount <- 5` the scheme is the value's.
            let defines_item = hir.root.is_some_and(|root| {
                matches!(hir.kind(root), ExpressionKind::Assign { target, .. } if *target == expression)
            });
            let exported = naming.and_then(|naming| {
                if names_item {
                    return Some(global_scheme(db, position.item));
                }
                defines_item.then_some(())?;
                let binding = naming.resolutions.get(&expression)?;
                (naming.bindings.get(binding)?.kind == BindingKind::TopLevel).then_some(())?;
                check.scheme.clone()
            });
            // An instantiated use has lost its binders and constraints; the scheme it
            // instantiated says what it accepts.
            let referenced = || {
                naming.filter(|naming| naming.non_locals.contains_key(&expression))?;
                contains_inference_var(db, ty).then_some(())?;
                referenced_scheme(db, files, name, (position.item, check), expression)
            };
            // Render the whole scheme so the `<T>` prefix explains `T`, matching the inlay hint.
            // A local's type names the item's own type parameters as its signature letters them.
            let (mut scheme, outer) = match exported.or_else(referenced) {
                Some(scheme) => (scheme, &[][..]),
                None => (TypeScheme::monomorphic(ty), item_binders(check)),
            };
            scheme.body = without_impossible_vectors(db, scheme.body);
            (
                hover_lines(db, name, &scheme, outer),
                hover_definition(db, files, position.item, expression),
            )
        }
        (
            None,
            ExpressionKind::Namespace {
                name: Some(name), ..
            },
        ) => (
            hover_lines(db, name, &TypeScheme::monomorphic(ty), &[]),
            hover_definition(db, files, position.item, expression),
        ),
        _ => (vec![TypeRenderer::default().render(db, ty)], None),
    };

    Some(Hover {
        range: trim_trailing_trivia(file.text(db), hir.range(expression) + position.item_offset),
        lines,
        definition,
    })
}

/// A name that is not an expression of its own, so the expression-based hover would widen past
/// it: a parameter or loop variable where it is declared, a tag or a field in a `match` pattern,
/// a field name in a record literal or tag payload, the field after `$`, and the column a `:=`
/// writes.
struct Member<'db> {
    /// Item-relative; a tag's range starts at its `:`.
    range: TextRange,
    /// `Some` for a field or column, which hovers as `name: type`; a tag hovers as its type.
    label: Option<String>,
    ty: Ty<'db>,
}

fn member_at<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    hir: &Module,
    check: &ItemCheck<'db>,
    relative: TextSize,
) -> Option<Member<'db>> {
    let tag_range = |name_range: TextRange| {
        let start = name_range.start().checked_sub(TextSize::from(1))?;
        Some(TextRange::new(start, name_range.end()))
    };
    for (index, pattern) in hir.patterns().iter().enumerate() {
        if !pattern.range.contains_inclusive(relative) {
            continue;
        }
        match &pattern.kind {
            PatternKind::Tag { name, .. } => {
                let range: TextRange = tag_range(hir.name_range(*name))?;
                if range.contains_inclusive(relative) {
                    let ty = check.editor().pattern_types.get(PatId::new(index))?;
                    return Some(Member {
                        range,
                        label: None,
                        ty,
                    });
                }
            }
            PatternKind::Record { fields, .. } => {
                if let Some(field) = hir[fields]
                    .iter()
                    .find(|field| field.name_range.contains_inclusive(relative))
                {
                    return Some(Member {
                        range: field.name_range,
                        label: Some(field.name.to_string()),
                        ty: check.editor().pattern_types.get(field.pattern)?,
                    });
                }
            }
            _ => {}
        }
    }
    for (index, (kind, range)) in hir.kinds().iter().zip(hir.ranges()).enumerate() {
        if !range.contains_inclusive(relative) {
            continue;
        }
        match kind {
            ExpressionKind::Function { parameters, .. } => {
                if let Some(parameter) = hir[parameters]
                    .iter()
                    .find(|parameter| parameter.range.contains_inclusive(relative))
                {
                    // A function in a block another function evaluates is not checked, and one
                    // declared as something else has no parameter types to show.
                    let Some(TyKind::Function(function)) = check
                        .editor()
                        .expression_types
                        .get(&ExprId::new(index))
                        .map(|checked| checked.kind(db))
                    else {
                        return Some(Member {
                            range: parameter.range,
                            label: Some(parameter.name.to_string()),
                            ty: unknown(db),
                        });
                    };
                    let ty = match parameter.name.as_str() {
                        "..." => function.variadic.as_ref()?.element,
                        name => {
                            function
                                .named
                                .iter()
                                .find(|field| field.name.text(db) == name)?
                                .ty
                        }
                    };
                    return Some(Member {
                        range: parameter.range,
                        label: Some(parameter.name.to_string()),
                        ty,
                    });
                }
            }
            ExpressionKind::For {
                variable: Some(variable),
                ..
            } if hir.name_range(*variable).contains_inclusive(relative) => {
                return Some(Member {
                    range: hir.name_range(*variable),
                    label: Some(hir.name(*variable).to_string()),
                    ty: check
                        .editor()
                        .loop_variables
                        .get(&ExprId::new(index))
                        .copied()
                        .unwrap_or_else(|| unknown(db)),
                });
            }
            ExpressionKind::Record(fields) => {
                if let Some(field) = hir[fields]
                    .iter()
                    .find(|field| field.name_range.contains_inclusive(relative))
                {
                    return Some(Member {
                        range: field.name_range,
                        label: Some(field.name.to_string()),
                        ty: *check.editor().expression_types.get(&field.value)?,
                    });
                }
            }
            ExpressionKind::Field {
                target,
                name: Some(name),
                ..
            } if hir.name_range(*name).contains_inclusive(relative) => {
                let NameSite {
                    name,
                    range: name_range,
                } = hir[name];
                // An assignment target records no type of its own, but its record still says
                // what the field holds, and failing that, the assigned value does.
                let field = ExprId::new(index);
                let assigned = || {
                    hir.expressions()
                        .find_map(|expression| match expression.kind {
                            ExpressionKind::Assign { target, value, .. } if *target == field => {
                                check.editor().expression_types.get(value).copied()
                            }
                            _ => None,
                        })
                };
                let ty = check
                    .editor()
                    .expression_types
                    .get(&field)
                    .copied()
                    .or_else(|| {
                        field_type(db, *check.editor().expression_types.get(target)?, &name)
                    })
                    .or_else(assigned)?;
                return Some(Member {
                    range: name_range,
                    label: Some(name.to_string()),
                    ty,
                });
            }
            ExpressionKind::Literal(LiteralKind::String(name)) => {
                let name = &hir[name];
                if let Some(columns) = dataframe_columns_for(db, file, hir, check, range)
                    && let Some(column) = columns.iter().find(|column| column.name.text(db) == name)
                {
                    return Some(Member {
                        range,
                        label: Some(name.to_string()),
                        ty: column.ty,
                    });
                }
            }
            ExpressionKind::Index {
                double: false,
                arguments,
                ..
            } => {
                if let Some(member) = updated_column_at(
                    db,
                    hir,
                    check,
                    ExprId::new(index),
                    &hir[arguments],
                    relative,
                ) {
                    return Some(member);
                }
            }
            _ => {}
        }
    }
    None
}

fn field_type<'db>(db: &'db dyn Db, ty: Ty<'db>, name: &str) -> Option<Ty<'db>> {
    match ty.kind(db) {
        TyKind::Record(fields) | TyKind::Frame(_, Some(fields), _) => fields
            .iter()
            .find(|field| field.name.text(db) == name)
            .map(|field| field.ty),
        TyKind::NativeRecord(fields, _) => fields
            .iter()
            .find(|field| field.name.text(db) == name)
            .map(|field| field.ty),
        _ => None,
    }
}

/// `x[, name := value]` and `x[, c("a", "b") := ...]` name the columns they write; the query's
/// result frame says what each now holds.
fn updated_column_at<'db>(
    db: &'db dyn Db,
    hir: &Module,
    check: &ItemCheck<'db>,
    query: ExprId,
    arguments: &[Argument],
    relative: TextSize,
) -> Option<Member<'db>> {
    let TyKind::Frame(_, Some(columns), _) = check.editor().expression_types.get(&query)?.kind(db)
    else {
        return None;
    };
    let column_ty = |name: &str| {
        columns
            .iter()
            .find(|column| column.name.text(db) == name)
            .map(|column| column.ty)
    };
    for argument in arguments {
        let Some(value) = argument.value else {
            continue;
        };
        let ExpressionKind::Call {
            callee,
            arguments: update,
        } = &hir.kind(value)
        else {
            continue;
        };
        if !matches!(&hir.kind(*callee), ExpressionKind::NameRef(name) if name.as_str() == ":=") {
            continue;
        }
        let Some(target) = hir[update].first().and_then(|argument| argument.value) else {
            continue;
        };
        if !hir.range(target).contains_inclusive(relative) {
            continue;
        }
        let (name, range) = match hir.kind(target) {
            ExpressionKind::NameRef(name) => (name.to_string(), hir.range(target)),
            // `c("a", "b") := ...`: the string under the cursor names the column.
            ExpressionKind::Call { arguments, .. } => hir[arguments]
                .iter()
                .filter_map(|argument| argument.value)
                .find(|&value| hir.range(value).contains_inclusive(relative))
                .and_then(|value| match hir.kind(value) {
                    ExpressionKind::Literal(LiteralKind::String(text)) => {
                        Some((hir[text].to_string(), hir.range(value)))
                    }
                    _ => None,
                })?,
            _ => return None,
        };
        return Some(Member {
            ty: column_ty(&name)?,
            label: Some(name),
            range,
        });
    }
    None
}

/// `outer` are the binders of the item around a local, which the local's type reads.
fn hover_lines<'db>(
    db: &'db dyn Db,
    name: &str,
    scheme: &TypeScheme<'db>,
    outer: &[Binder<'db>],
) -> Vec<String> {
    const WIDTH: usize = 80;
    let mut renderer = renderer_within(db, outer, scheme.body);
    let line = format!("{name}: {}", renderer.render_scheme(db, scheme));
    let TyKind::Function(function) = scheme.body.kind(db) else {
        return vec![line];
    };
    if line.chars().count() <= WIDTH {
        return vec![line];
    }
    let mut renderer = renderer_within(db, outer, scheme.body);
    let binders = renderer
        .render_binder_prefix(db, &scheme.binders)
        .map(|prefix| format!("{prefix} "))
        .unwrap_or_default();
    let (label, parameters) =
        render_signature(db, &mut renderer, format!("{name}: {binders}"), function);
    let (Some(first), Some(last)) = (parameters.first(), parameters.last()) else {
        return vec![line];
    };
    let mut lines = vec![label[..usize::from(first.start())].to_owned()];
    for parameter in &parameters {
        lines.push(format!(
            "  {},",
            &label[usize::from(parameter.start())..usize::from(parameter.end())]
        ));
    }
    lines.push(label[usize::from(last.end())..].to_owned());
    lines
}

/// The binders of an item's own scheme, which its locals' types read as rigid variables.
fn item_binders<'a, 'db>(check: &'a ItemCheck<'db>) -> &'a [Binder<'db>] {
    check
        .scheme
        .as_ref()
        .map_or(&[][..], |scheme| &scheme.binders[..])
}

/// A renderer for `ty` that letters `outer` first, as the signature that binds them does, so
/// a type naming the signature's parameters reads with the same names. A type naming none of
/// them letters its own variables from `T`.
fn renderer_within<'db>(db: &'db dyn Db, outer: &[Binder<'db>], ty: Ty<'db>) -> TypeRenderer<'db> {
    let mut renderer = TypeRenderer::default();
    if contains_rigid(ty) {
        // Only the lettering is wanted here; the prefix is the signature's to show.
        renderer.render_binder_prefix(db, outer);
    }
    renderer
}

/// What a hover says about where the name at `expression` is defined, which is where "go to
/// definition" leads from it. A name only an installed package defines has no link here: `hover`
/// attaches that package's help page.
fn hover_definition<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    item: Item<'db>,
    expression: ExprId,
) -> Option<HoverDefinition> {
    let naming = item_naming(db, item).as_ref()?;
    let target = expression_target(db, files, item, naming, expression)?;
    let target = through_copies(db, files, target)?;
    let local = matches!(target, Target::Slot { .. });
    if let Target::StubGlobal(name) = &target {
        return stub_hover_definition(db, name);
    }
    if !matches!(target, Target::Slot { .. } | Target::Global(_)) {
        return None;
    }
    let DefinitionTarget::Project(target) = single_definition(db, files, target)? else {
        return None;
    };
    Some(if local {
        HoverDefinition::Local {
            target,
            maybe_undefined: naming.maybe_undefined.contains(&expression),
        }
    } else {
        HoverDefinition::Global { target }
    })
}

fn hidden_by_prelude(db: &dyn Db, name: &str) -> bool {
    stubs(db).is_some_and(|library| outside_prelude(db, library, name))
}

fn stub_hover_definition(db: &dyn Db, name: &str) -> Option<HoverDefinition> {
    Some(HoverDefinition::Stub {
        namespace: declaring_namespace(db, name)?.to_owned(),
        overloads: stubs(db)?.schemes.get(name).map_or(0, Vec::len),
        declaration: stub_target(db, name),
        documentation: stubs(db)?.documentation.get(name).cloned(),
    })
}

fn item_target(db: &dyn Db, item: Item<'_>) -> Option<NavigationTarget> {
    let node = item_node(db, item)?;
    Some(NavigationTarget {
        file: *item.file(db),
        range: item_name_range(db, item).unwrap_or_else(|| node.text_range()),
    })
}

/// A stub-declared name with no stub source to show, like a base primitive whose signature the
/// stubs synthesize, navigates to its package like a name without stubs.
fn library_target(db: &dyn Db, name: String) -> PackageTarget {
    let mut packages = candidate_packages(db, &name);
    if let Some(namespace) = declaring_namespace(db, &name) {
        packages.retain(|package| package != namespace);
        packages.insert(0, namespace.to_owned());
    }
    PackageTarget { packages, name }
}

/// The packages R would search for a bare `name` from the project, in order.
fn candidate_packages(db: &dyn Db, name: &str) -> Vec<String> {
    let mut packages: Vec<String> = Vec::new();
    let mut push = |package: &str| {
        if !packages.iter().any(|seen| seen == package) && !is_own_package(db, package) {
            packages.push(package.to_owned());
        }
    };
    if let Some(metadata) = PackageMetadata::try_get(db) {
        let imports = metadata.imports(db);
        for (package, imported) in imports {
            if imported.as_deref() == Some(name) {
                push(package);
            }
        }
        for (package, imported) in imports {
            if imported.is_none() {
                push(package);
            }
        }
        for package in metadata.attached(db) {
            push(package);
        }
    }
    for package in DEFAULT_SEARCH_PATH {
        push(package);
    }
    packages
}

/// The packages R attaches at startup, last searched first-to-last after the project's own
/// imports.
const DEFAULT_SEARCH_PATH: [&str; 7] = [
    "base",
    "stats",
    "utils",
    "methods",
    "graphics",
    "grDevices",
    "datasets",
];

fn stub_target(db: &dyn Db, name: &str) -> Option<StubTarget> {
    stub_declaration(db, name).map(|declaration| StubTarget {
        source_index: declaration.source_index,
        range: declaration.range,
    })
}

/// Where a stub declares the type `name`, which is not where it declares a value of that name.
fn stub_type_target(db: &dyn Db, name: &str) -> Option<StubTarget> {
    stub_type_declaration(db, name).map(|declaration| StubTarget {
        source_index: declaration.source_index,
        range: declaration.range,
    })
}

fn declaring_item<'db>(db: &'db dyn Db, files: ProjectFiles, name: &str) -> Option<Item<'db>> {
    package_definitions(db, files)
        .get(&Symbol::new(name))
        .copied()
        .or_else(|| project_declarations(db, files).get(name).copied())
}

/// The item whose top-level write of `name` the read `reference` in `item` reaches, as the checker
/// resolves it: the nearest earlier writer in the file for a read at top level, and for a read
/// inside a function the file's last writer in a script or the package's definition.
fn reaching_item<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    item: Item<'db>,
    reference: ExprId,
    name: &str,
) -> Option<Item<'db>> {
    let deferred = inside_function(item_hir(db, item).as_ref()?, reference);
    let package_wide = deferred && *item.file(db).kind(db) == DocumentKind::Package;
    (!package_wide)
        .then(|| reaching_writer(db, item, name, deferred))
        .flatten()
        .or_else(|| declaring_item(db, files, name))
}

/// The first function or value item of each name across every project file, scripts and tests
/// included. Field resolution asks for every library call head it follows, and a miss would
/// otherwise scan every file's items.
#[salsa::tracked(returns(ref))]
fn project_declarations<'db>(db: &'db dyn Db, files: ProjectFiles) -> HashMap<String, Item<'db>> {
    let mut declarations = HashMap::new();
    for &file in files.files(db) {
        for name in global_names(db, file) {
            if let Some(item) = name.item {
                declarations.entry(name.name.clone()).or_insert(item);
            }
        }
    }
    declarations
}

/// Without a committed overload, the last stub candidate: by corpus convention the most general.
fn referenced_scheme<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    name: &str,
    (item, check): (Item<'db>, &ItemCheck<'db>),
    reference: ExprId,
) -> Option<TypeScheme<'db>> {
    if let Some(writer) = reaching_item(db, files, item, reference, name) {
        return Some(global_scheme(db, writer));
    }
    if hidden_by_prelude(db, name) {
        return None;
    }
    let candidates = stubs(db)?.schemes.get(name)?;
    let index = check
        .editor()
        .selected_overloads
        .get(&reference)
        .copied()
        .unwrap_or(candidates.len().saturating_sub(1));
    candidates.get(index).cloned()
}

pub fn hover_debug(db: &dyn Db, file: SourceFile, offset: TextSize) -> Vec<DebugSection> {
    let mut sections = Vec::new();
    if let Some(position) = position_in_item(db, file, offset)
        && let Some(hir) = item_hir(db, position.item)
        && let Some(expression) = position.expression_at()
    {
        sections.push(DebugSection {
            title: "Lowering",
            body: format!("{:#?} @ {:?}", hir.kind(expression), hir.range(expression)),
        });
        if let Some(naming) = item_naming(db, position.item) {
            let body = match naming.resolutions.get(&expression) {
                Some(binding) => match naming.bindings.get(binding) {
                    Some(info) => format!(
                        "slot `{}` ({:?}, declared at {:?})",
                        info.name, info.kind, info.range
                    ),
                    None => "slot (missing binding info)".to_owned(),
                },
                None => match naming.non_locals.get(&expression) {
                    Some(name) => format!("non-local `{name}`"),
                    None => "no resolution recorded".to_owned(),
                },
            };
            sections.push(DebugSection {
                title: "Naming",
                body,
            });
        }
    }
    if let Some(token) = semantics::parse(db, file)
        .syntax_node()
        .token_at_offset(offset)
        .right_biased()
    {
        let chain: Vec<String> = once((token.kind(), token.text_range()))
            .chain(
                token
                    .parent_ancestors()
                    .map(|node| (node.kind(), node.text_range())),
            )
            .map(|(kind, range)| format!("{kind:?}@{range:?}"))
            .collect();
        sections.push(DebugSection {
            title: "Parsing",
            body: chain.join("\n"),
        });
    }
    sections
}

fn trim_trailing_trivia(text: &str, range: TextRange) -> TextRange {
    let start = usize::from(range.start()).min(text.len());
    let end = usize::from(range.end()).min(text.len());
    let trimmed = text[start..end].trim_end().len();
    TextRange::new(range.start(), TextSize::from((start + trimmed) as u32))
}

/// Usually one target. A `$` field read whose receiver can come from several constructions
/// (the branches of an `if`, or a fallback by name) has one per declaring site.
pub fn definition(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Vec<DefinitionTarget> {
    let Some(target) = target_at(db, files, file, offset) else {
        return Vec::new();
    };
    if let Target::Field(field) = &target {
        let producers = field.producers.iter().filter_map(|producer| {
            let callee = target_at(db, files, producer.file, producer.range.start())?;
            single_definition(db, files, callee)
        });
        return field
            .sites
            .iter()
            .map(|site| DefinitionTarget::Project(*site))
            .chain(producers)
            .collect();
    }
    single_definition(db, files, target).into_iter().collect()
}

fn single_definition(
    db: &dyn Db,
    files: ProjectFiles,
    target: Target<'_>,
) -> Option<DefinitionTarget> {
    match target {
        Target::Field(_) => None,
        Target::Package(target) => Some(DefinitionTarget::Package(target)),
        Target::Slot { item, binding } => {
            let info = item_naming(db, item).as_ref()?.bindings.get(&binding)?;
            let item_offset = item_node(db, item)?.text_range().start();
            // A named argument reaches the parameter of a function in another file.
            Some(DefinitionTarget::Project(NavigationTarget {
                file: *item.file(db),
                range: info.range + item_offset,
            }))
        }
        Target::TypeName(name) => type_name_definition(db, files, &name),
        Target::StubGlobal(name) => Some(match stub_target(db, &name) {
            Some(target) => DefinitionTarget::Stub(target),
            None => DefinitionTarget::Package(library_target(db, name)),
        }),
        Target::TypeParameter(occurrences) => occurrences
            .into_iter()
            .find(|occurrence| occurrence.is_declaration)
            .map(declaration_target),
        Target::Tag(name) => tag_occurrences(db, files, &name)
            .into_iter()
            .find(|occurrence| occurrence.is_declaration)
            .map(declaration_target)
            .or_else(|| stub_tag_target(db, &name).map(DefinitionTarget::Stub)),
        target @ (Target::Global(_) | Target::S4 { .. }) => {
            if let Target::Global(name) = &target
                && let Some(winner) = package_definitions(db, files).get(&Symbol::new(name))
            {
                return item_target(db, *winner).map(DefinitionTarget::Project);
            }
            occurrences(db, files, &target)
                .into_iter()
                .find(|occurrence| occurrence.is_declaration)
                .map(declaration_target)
        }
    }
}

/// The last declaration wins, matching the project definition table's fold order.
fn type_name_definition(db: &dyn Db, files: ProjectFiles, name: &str) -> Option<DefinitionTarget> {
    type_name_occurrences(db, files, name)
        .into_iter()
        .rfind(|occurrence| occurrence.is_declaration)
        .map(declaration_target)
        .or_else(|| stub_type_target(db, name).map(DefinitionTarget::Stub))
}

fn declaration_target(occurrence: Occurrence) -> DefinitionTarget {
    DefinitionTarget::Project(NavigationTarget {
        file: occurrence.file,
        range: occurrence.range,
    })
}

pub fn references(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
    include_declaration: bool,
) -> Vec<Occurrence> {
    let Some(target) = target_at(db, files, file, offset) else {
        return Vec::new();
    };
    occurrences(db, files, &target)
        .into_iter()
        .filter(|occurrence| include_declaration || !occurrence.is_declaration)
        .collect()
}

pub fn rename(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<Vec<Occurrence>> {
    let target = target_at(db, files, file, offset)?;
    // The library fixes the names it declares: renaming the project's uses of a library tag or
    // type would leave them pointing at nothing.
    match &target {
        Target::Tag(name) if stub_mentions_tag(db, name) => return None,
        Target::Field(field) if !fields::field_occurrences(db, files, field).renamable => {
            return None;
        }
        Target::Slot { item, binding }
            if !named_argument_occurrences(db, files, *item, *binding, &mut Vec::new()) =>
        {
            return None;
        }
        _ => {}
    }
    let occurrences = occurrences(db, files, &target);
    if matches!(target, Target::TypeName(_))
        && !occurrences
            .iter()
            .any(|occurrence| occurrence.is_declaration)
    {
        return None;
    }
    (!occurrences.is_empty()).then_some(occurrences)
}

/// A project function in a call hierarchy, or the top-level statement or value a call sits in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallHierarchyItem {
    pub name: String,
    pub detail: Option<String>,
    pub is_function: bool,
    pub file: SourceFile,
    pub range: TextRange,
    pub selection: TextRange,
}

/// For incoming calls `item` is the caller, for outgoing calls the callee. `ranges` are the
/// called names in the caller's file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CallHierarchyCall {
    pub item: CallHierarchyItem,
    pub ranges: Vec<TextRange>,
}

/// The project's top-level function named at `offset`, by its definition or any use. A function
/// from a package has no callers in the project worth listing apart from its references, and no
/// body to list calls from, so it is not an item.
pub fn call_hierarchy_item(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<CallHierarchyItem> {
    let Target::Global(name) = target_at(db, files, file, offset)? else {
        return None;
    };
    project_function_item(db, files, &name)
}

/// Grouped by caller in the order the references walk finds them. Only calls count: passing the
/// function as a value, as in `lapply(xs, f)`, is a reference but not a call.
pub fn incoming_calls(
    db: &dyn Db,
    files: ProjectFiles,
    callee: &CallHierarchyItem,
) -> Vec<CallHierarchyCall> {
    let mut calls: Vec<CallHierarchyCall> = Vec::new();
    for occurrence in occurrences(db, files, &Target::Global(callee.name.clone())) {
        if occurrence.is_declaration || !is_call_head(db, occurrence.file, occurrence.range) {
            continue;
        }
        let Some(caller) = enclosing_item(db, occurrence.file, occurrence.range.start()) else {
            continue;
        };
        match calls.iter_mut().find(|call| call.item == caller) {
            Some(call) => call.ranges.push(occurrence.range),
            None => calls.push(CallHierarchyCall {
                item: caller,
                ranges: vec![occurrence.range],
            }),
        }
    }
    calls
}

/// The project functions `caller` calls by name, in the order of their first call.
pub fn outgoing_calls(
    db: &dyn Db,
    files: ProjectFiles,
    caller: &CallHierarchyItem,
) -> Vec<CallHierarchyCall> {
    let root = semantics::parse(db, caller.file).syntax_node();
    let Some(body) = root
        .descendants()
        .find(|node| node.text_range() == caller.range)
    else {
        return Vec::new();
    };
    let mut calls: Vec<CallHierarchyCall> = Vec::new();
    for call in body.descendants().filter(|node| node.kind() == CALL_EXPR) {
        let Some(head) = call.first_child().filter(|head| head.kind() == NAME) else {
            continue;
        };
        let range = head.text_range();
        let Some(Target::Global(name)) = target_at(db, files, caller.file, range.start()) else {
            continue;
        };
        let Some(callee) = project_function_item(db, files, &name) else {
            continue;
        };
        match calls.iter_mut().find(|existing| existing.item == callee) {
            Some(existing) => existing.ranges.push(range),
            None => calls.push(CallHierarchyCall {
                item: callee,
                ranges: vec![range],
            }),
        }
    }
    calls
}

fn project_function_item(
    db: &dyn Db,
    files: ProjectFiles,
    name: &str,
) -> Option<CallHierarchyItem> {
    let &item = package_definitions(db, files).get(&Symbol::lookup(name)?)?;
    if !matches!(*item.kind(db), ItemKind::Function) {
        return None;
    }
    hierarchy_item(db, item)
}

/// The top-level item around `offset`. A statement has no name of its own, so it is listed as
/// the top level of its file.
fn enclosing_item(db: &dyn Db, file: SourceFile, offset: TextSize) -> Option<CallHierarchyItem> {
    let item = item_tree(db, file)
        .iter()
        .copied()
        .find(|item| item_node(db, *item).is_some_and(|node| node.text_range().contains(offset)))?;
    hierarchy_item(db, item)
}

fn hierarchy_item(db: &dyn Db, item: Item<'_>) -> Option<CallHierarchyItem> {
    let node = item_node(db, item)?;
    let range = node.text_range();
    let is_function = matches!(*item.kind(db), ItemKind::Function);
    Some(CallHierarchyItem {
        name: item
            .name(db)
            .map_or("(top level)", Symbol::as_str)
            .to_owned(),
        detail: if is_function {
            function_detail(&node)
        } else {
            None
        },
        is_function,
        file: *item.file(db),
        range,
        selection: item_name_range(db, item).unwrap_or(range),
    })
}

/// Whether the name at `range` is the head of a call, `f` in `f(x)`.
fn is_call_head(db: &dyn Db, file: SourceFile, range: TextRange) -> bool {
    let root = semantics::parse(db, file).syntax_node();
    if !root.text_range().contains_range(range) {
        return false;
    }
    let name = match root.covering_element(range) {
        SyntaxElement::Node(node) => Some(node),
        SyntaxElement::Token(token) => token.parent(),
    };
    name.filter(|name| name.kind() == NAME)
        .and_then(|name| {
            let call = name.parent()?;
            (call.kind() == CALL_EXPR && call.first_child().as_ref() == Some(&name)).then_some(())
        })
        .is_some()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlayHint {
    pub offset: TextSize,
    pub label: String,
    pub kind: InlayHintKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InlayHintKind {
    /// `: T` after an assigned name or a loop variable.
    Type,
    /// `name = ` before a positional argument.
    Parameter,
}

/// A function type is hinted when it contains no `Unknown`; any other type must be fully
/// concrete, so partially inferred values show nothing.
pub fn inlay_hints(db: &dyn Db, file: SourceFile, viewport: Option<TextRange>) -> Vec<InlayHint> {
    let text = file.text(db);
    let mut hints = Vec::new();
    for &item in item_tree(db, file) {
        let Some(node) = item_node(db, item) else {
            continue;
        };
        if viewport.is_some_and(|viewport| !ranges_overlap(node.text_range(), viewport)) {
            continue;
        }
        let Some(hir) = item_hir(db, item) else {
            continue;
        };
        let Some(check) = item_check(db, item) else {
            continue;
        };
        // Only a surviving payload types the binding: refused, definitions-only, and toggle-only
        // blocks leave it hintable.
        let annotated = item_annotations(db, item)
            .root
            .as_deref()
            .is_some_and(|annotation| {
                annotation.declared.is_some()
                    || annotation.new_nominal.is_some()
                    || annotation.trusted
            });
        // A hint on an annotated nested statement would restate the line above.
        let annotated_expressions: BTreeSet<ExprId> = item_annotations(db, item)
            .expressions
            .iter()
            .map(|(id, _)| *id)
            .collect();

        for (index, kind) in hir.kinds().iter().enumerate() {
            if let ExpressionKind::For {
                variable: Some(variable),
                ..
            } = kind
            {
                let variable_range = hir.name_range(*variable);
                if let Some(&ty) = check.editor().loop_variables.get(&ExprId::new(index))
                    && is_hintable(db, ty, false)
                {
                    hints.push(InlayHint {
                        offset: variable_range.end() + node.text_range().start(),
                        label: format!(": {}", TypeRenderer::default().render(db, ty)),
                        kind: InlayHintKind::Type,
                    });
                }
                continue;
            }
            // The one argument of a one-argument call is obvious from the call itself.
            if let ExpressionKind::Call { callee, arguments } = kind
                && hir[*arguments]
                    .iter()
                    .filter(|argument| argument.name.is_none() && argument.value.is_some())
                    .count()
                    > 1
                && let Some(&callee_type) = check.editor().expression_types.get(callee)
                && let TyKind::Function(function) = callee_type.kind(db)
            {
                let offset = node.text_range().start();
                for (value, name) in
                    positional_parameters(db, function, &hir[*arguments], hir, *callee)
                {
                    let range = hir.range(value) + offset;
                    let written = text
                        .get(usize::from(range.start())..usize::from(range.end()))
                        .unwrap_or_default();
                    if parameter_hint_is_noise(name, written) {
                        continue;
                    }
                    hints.push(InlayHint {
                        offset: range.start(),
                        label: format!("{name} = "),
                        kind: InlayHintKind::Parameter,
                    });
                }
                continue;
            }
            let ExpressionKind::Assign { target, value, .. } = kind else {
                continue;
            };
            if !matches!(hir.kind(*target), ExpressionKind::NameRef(_)) {
                continue;
            }
            let id = ExprId::new(index);
            let is_root = hir.root == Some(id);
            if (is_root && annotated)
                || annotated_expressions.contains(&id)
                || spells_its_type(hir, &node, *value)
            {
                continue;
            }
            let Some(scheme) = inferred_scheme(db, check, id, *value, is_root) else {
                continue;
            };
            // A function's types sit in its header, at the places an inline annotation would put
            // them, so each parameter reads with its own type.
            if matches!(hir.kind(*value), ExpressionKind::Function { .. })
                && let Some(edits) = inline_annotation_edits(
                    db,
                    &node,
                    &scheme,
                    hir.range(*target) + node.text_range().start(),
                    hir.range(*value) + node.text_range().start(),
                )
            {
                hints.extend(edits.into_iter().map(|edit| InlayHint {
                    offset: edit.range.start(),
                    label: edit.replacement,
                    kind: InlayHintKind::Type,
                }));
                continue;
            }
            let mut renderer = if is_root {
                TypeRenderer::default()
            } else {
                renderer_within(db, item_binders(check), scheme.body)
            };
            let label = renderer.render_scheme(db, &scheme);
            hints.push(InlayHint {
                offset: hir.range(*target).end() + node.text_range().start(),
                label: format!(": {label}"),
                kind: InlayHintKind::Type,
            });
        }
    }
    hints.sort_by_key(|hint| hint.offset);
    hints
}

/// Each positional argument with the parameter it fills, matched the way the checker matches
/// it, up to a forwarded `...`. A piped value is left out: it is written before the call, so a hint there would sit at
/// the head of the chain.
fn positional_parameters<'db>(
    db: &'db dyn Db,
    function: &FunctionType<'db>,
    arguments: &[Argument],
    hir: &Module,
    callee: ExprId,
) -> Vec<(ExprId, &'db str)> {
    let names: Vec<Option<Symbol>> = arguments
        .iter()
        .map(|argument| hir.argument_name(argument))
        .collect();
    let shapes: Vec<ArgumentShape> = arguments
        .iter()
        .zip(&names)
        .map(|(argument, name)| {
            ArgumentShape {
            name: name.as_deref(),
            forwards_dots: name.is_none()
                && argument.value.is_some_and(|value| {
                    matches!(hir.kind(value), ExpressionKind::NameRef(name) if name == "...")
                }),
        }
        })
        .collect();
    let callee_end = hir.range(callee).end();
    // A forwarded `...` carries an unknown number of values, so later positions are guesses.
    let known = shapes
        .iter()
        .position(|shape| shape.forwards_dots)
        .unwrap_or(shapes.len());
    let arena = Bump::new();
    argument_targets(db, &arena, function, &shapes)
        .iter()
        .copied()
        .zip(arguments)
        .take(known)
        .filter(|(_, argument)| argument.name.is_none())
        .filter_map(|(target, argument)| {
            let Some(ArgumentTarget::Named(slot)) = target else {
                return None;
            };
            let value = argument.value?;
            (hir.range(value).start() >= callee_end)
                .then(|| Some((value, function.named.get(slot)?.name.text(db))))?
        })
        .collect()
}

/// A hint that tells the reader nothing: a one-letter parameter such as `x` or `.f`, or an
/// argument that already spells the parameter's name.
fn parameter_hint_is_noise(parameter: &str, argument: &str) -> bool {
    parameter.trim_start_matches('.').chars().count() <= 1
        || argument == parameter
        || argument.ends_with(&format!("${parameter}"))
}

/// A value that already names its own type: a nominal constructor `@Money(1)`, whose hint would
/// repeat `Money`, and a payload-free tag such as `:None`, whose hint would repeat the tag.
fn spells_its_type(hir: &Module, item_node: &SyntaxNode, value: ExprId) -> bool {
    if matches!(hir.kind(value), ExpressionKind::Tag { payload: None, .. }) {
        return true;
    }
    let range = hir.range(value) + item_node.text_range().start();
    item_node.text_range().contains_range(range)
        && matches!(
            item_node.covering_element(range),
            SyntaxElement::Node(node) if node.kind() == NEW_EXPR
        )
}

pub fn semantic_tokens(db: &dyn Db, file: SourceFile) -> Vec<(TextRange, SemanticClass)> {
    let root = semantics::parse(db, file).syntax_node();
    let mut spans = Vec::new();
    // A read is a parameter, or a library function, only by resolution, which the syntax alone
    // cannot tell.
    let mut parameter_reads: HashSet<TextSize> = HashSet::new();
    let mut library_reads: HashSet<TextSize> = HashSet::new();
    let mut column_reads: HashSet<TextSize> = HashSet::new();
    let files = ProjectFiles::try_get(db);
    // R6 members and S4 slots are named by call arguments, so the outline's reading of those
    // calls decides them, which keeps one definition of what a member is.
    let mut member_names: HashMap<TextSize, SemanticClass> = HashMap::new();
    for call in root.descendants().filter(|node| node.kind() == CALL_EXPR) {
        let Some(construct) = classify_symbol_call(&call) else {
            continue;
        };
        for member in construct.children {
            let class = match member.kind {
                DocumentSymbolKind::R6Method => SemanticClass::Method,
                _ => SemanticClass::Property,
            };
            member_names.insert(member.selection.start(), class);
        }
    }
    for &item in item_tree(db, file) {
        let (Some(node), Some(hir), Some(naming)) = (
            item_node(db, item),
            item_hir(db, item),
            item_naming(db, item),
        ) else {
            continue;
        };
        let offset = node.text_range().start();
        for (expression, binding) in naming.resolutions.iter() {
            if naming
                .bindings
                .get(binding)
                .is_some_and(|info| info.kind == BindingKind::Parameter)
            {
                parameter_reads.insert(hir.range(*expression).start() + offset);
            }
        }
        for (expression, name) in naming.non_locals.iter() {
            let project_defines =
                files.is_some_and(|files| global_declaration_exists(db, files, name));
            if !project_defines && stub_declaration(db, name).is_some() {
                library_reads.insert(hir.range(*expression).start() + offset);
            }
        }
        column_reads.extend(
            frame_column_reads(db, item, hir, naming)
                .into_iter()
                .map(|range| range.start() + offset),
        );
    }
    // Tokens arrive in order, so one region's binders serve all of its tokens.
    let mut current_region: Option<(SyntaxNode, Vec<String>)> = None;
    for token in root
        .descendants_with_tokens()
        .filter_map(SyntaxElement::into_token)
    {
        if token.text_range().is_empty() {
            continue;
        }
        let region = token
            .parent_ancestors()
            .find(|node| node.kind() == ANNOTATION || is_inline_annotation(node));
        let class = match region {
            Some(region) => {
                if current_region
                    .as_ref()
                    .is_none_or(|(node, _)| *node != region)
                {
                    let names = binder_names(&region);
                    current_region = Some((region.clone(), names));
                }
                let binders = current_region.as_ref().map_or(&[][..], |(_, names)| names);
                if region.kind() == TYPE_DEFINITION && region.first_token().as_ref() == Some(&token)
                {
                    Some(SemanticClass::Keyword)
                } else if tag_node_of(&token).is_some() {
                    Some(SemanticClass::Tag)
                } else {
                    classify_type_token(&token).map(|class| {
                        let names_binder = class == SemanticClass::Type
                            && is_type_parameter_token(&token)
                            && binders.iter().any(|name| name == token.text());
                        if names_binder {
                            SemanticClass::TypeParameter
                        } else {
                            class
                        }
                    })
                }
            }
            None => classify_ry_token(&token).or_else(|| {
                let start = token.text_range().start();
                if token.kind() == IDENT && parameter_reads.contains(&start) {
                    Some(SemanticClass::Parameter)
                } else if token.kind() == IDENT && column_reads.contains(&start) {
                    Some(SemanticClass::Property)
                } else if let Some(class) = member_names.get(&start) {
                    Some(*class)
                } else {
                    classify_r_name(&token).map(|class| match class {
                        SemanticClass::Function if library_reads.contains(&start) => {
                            SemanticClass::LibraryFunction
                        }
                        // `pkg::name` naming the project's own package reads its own function.
                        SemanticClass::LibraryFunction
                            if namespace_of(&token)
                                .is_some_and(|package| is_own_package(db, &package)) =>
                        {
                            SemanticClass::Function
                        }
                        class => class,
                    })
                }
            }),
        };
        if let Some(class) = class {
            spans.push((token.text_range(), class));
        }
    }
    spans
}

/// The bare names inside a frame query's brackets, `x[i, j, by]`, that read a column of `x` or
/// name one the query writes with `:=`. A name the code binds itself is a variable, and only an
/// item that has such a query pays for its type check.
fn frame_column_reads(
    db: &dyn Db,
    item: Item<'_>,
    hir: &Module,
    naming: &ItemNaming,
) -> Vec<TextRange> {
    let queries: Vec<(ExprId, ExprId, Vec<TextRange>)> = hir
        .expressions()
        .enumerate()
        .filter_map(|(index, expression)| match &expression.kind {
            ExpressionKind::Index {
                double: false,
                target,
                arguments,
            } => {
                let ranges: Vec<TextRange> = hir[arguments]
                    .iter()
                    .filter_map(|argument| argument.value.map(|value| hir.range(value)))
                    .collect();
                Some((ExprId::new(index), *target, ranges))
            }
            _ => None,
        })
        .collect();
    let candidates: Vec<(ExprId, &str)> = hir
        .expressions()
        .enumerate()
        .filter_map(|(index, expression)| match &expression.kind {
            ExpressionKind::NameRef(name) => Some((ExprId::new(index), name.as_str())),
            _ => None,
        })
        .filter(|(id, _)| !naming.resolutions.contains_key(id))
        .filter(|(id, _)| {
            let range = hir.range(*id);
            queries.iter().any(|(_, _, arguments)| {
                arguments
                    .iter()
                    .any(|argument| argument.contains_range(range))
            })
        })
        .collect();
    if candidates.is_empty() {
        return Vec::new();
    }
    let callees: HashSet<ExprId> = hir
        .expressions()
        .filter_map(|expression| match &expression.kind {
            ExpressionKind::Call { callee, .. } => Some(*callee),
            _ => None,
        })
        .collect();
    let Some(check) = item_check(db, item) else {
        return Vec::new();
    };
    let columns_of = |expression: ExprId| -> Vec<&str> {
        match check
            .editor()
            .expression_types
            .get(&expression)
            .map(|ty| ty.kind(db))
        {
            Some(TyKind::Frame(_, Some(columns), _)) => {
                columns.iter().map(|column| column.name.text(db)).collect()
            }
            _ => Vec::new(),
        }
    };
    let mut reads = Vec::new();
    for (query, target, arguments) in &queries {
        let mut columns = columns_of(*target);
        if columns.is_empty() {
            continue;
        }
        columns.extend(columns_of(*query));
        for &(id, name) in &candidates {
            let range = hir.range(id);
            if !callees.contains(&id)
                && columns.contains(&name)
                && arguments
                    .iter()
                    .any(|argument| argument.contains_range(range))
            {
                reads.push(range);
            }
        }
    }
    reads
}

/// The package `pkg` of the name token in `pkg::name` or `pkg:::name`.
fn namespace_of(token: &SyntaxToken) -> Option<String> {
    let namespace = token.parent()?.parent()?;
    (namespace.kind() == NAMESPACE_EXPR)
        .then(|| child_node(&namespace, NAME))
        .flatten()
        .map(|package| package.text().to_string())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureHelp {
    pub signatures: Vec<SignatureData>,
    pub active_signature: usize,
}

/// `parameters` are byte spans inside `label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignatureData {
    pub label: String,
    pub parameters: Vec<TextRange>,
    pub active_parameter: Option<usize>,
}

/// What the editor host reads from the installed R library for packages the stubs do not
/// declare. The analysis itself does no I/O, so these answers come from the host, and `()`
/// answers nothing.
pub trait Installed {
    /// The parameters of the function the target names.
    fn formals(&mut self, target: &PackageTarget) -> Option<Vec<Formal>>;
    /// The names the installed package exports.
    fn exports(&mut self, package: &str) -> Option<Arc<[String]>>;
}

impl Installed for () {
    fn formals(&mut self, _target: &PackageTarget) -> Option<Vec<Formal>> {
        None
    }

    fn exports(&mut self, _package: &str) -> Option<Arc<[String]>> {
        None
    }
}

impl<T: Installed> Installed for Option<T> {
    fn formals(&mut self, target: &PackageTarget) -> Option<Vec<Formal>> {
        self.as_mut()?.formals(target)
    }

    fn exports(&mut self, package: &str) -> Option<Arc<[String]>> {
        self.as_mut()?.exports(package)
    }
}

/// A parameter of a function the analysis has no type for, as R spells it: `...` is a formal
/// like any other, and `default` is the default's source text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Formal {
    pub name: String,
    pub default: Option<String>,
}

/// The parameters of the first function definition in `source`, for a host that reads code the
/// project does not hold, such as an installed package's generated source.
pub fn function_formals(source: &str) -> Option<Vec<Formal>> {
    // Only the first statement's own value counts: a name bound to data must not borrow the
    // parameters of the next function in the source.
    let statement = syntax::parse(source).syntax_node().first_child()?;
    let value = match statement.kind() {
        FUNCTION_DEF => statement,
        BINARY_EXPR => statement.last_child()?,
        _ => return None,
    };
    if value.kind() != FUNCTION_DEF {
        return None;
    }
    formals_of(&value)
}

/// The active parameter follows R's argument matching: a named argument takes the parameter it
/// names, a positional one the first open slot (parameters after `...` match by name only).
pub fn signature_help(db: &dyn Db, file: SourceFile, offset: TextSize) -> Option<SignatureHelp> {
    signature_help_with(db, file, offset, &mut ())
}

/// [`signature_help`] that can also show a call into an installed package the stubs do not
/// declare, whose parameters `installed` reads from the package.
pub fn signature_help_with(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    installed: &mut dyn Installed,
) -> Option<SignatureHelp> {
    let position = position_in_item(db, file, offset)?;
    let hir = item_hir(db, position.item).as_ref()?;
    let check = item_check(db, position.item)?;

    // The innermost call that has a signature wins, so a cursor in `c(...)` inside `f(...)`
    // still shows `f`.
    let mut calls: Vec<(TextRange, ExprId)> = hir
        .expressions()
        .enumerate()
        .filter(|(_, expression)| {
            matches!(expression.kind, ExpressionKind::Call { .. })
                && !expression.range.is_empty()
                && expression.range.contains_inclusive(position.relative)
        })
        .map(|(index, expression)| (expression.range, ExprId::new(index)))
        .collect();
    calls.sort_by_key(|(range, id)| (range.len(), range.start(), *id));

    let mut typed = None;
    for (range, id) in &calls {
        let ExpressionKind::Call { callee, arguments } = &hir.kind(*id) else {
            continue;
        };
        let arguments = &hir[arguments];
        let cursor_index = argument_index_at(db, position.item, hir, *range, arguments, offset);
        let function = check
            .editor()
            .expression_types
            .get(callee)
            .copied()
            .filter(|ty| matches!(ty.kind(db), TyKind::Function(_)));
        let name = callee_name(hir, *callee).map(|name| {
            if name == "." && is_query_list(db, position.item, hir, *id, *callee) {
                "list".to_owned()
            } else {
                name.to_string()
            }
        });
        let bare = matches!(hir.kind(*callee), ExpressionKind::NameRef(_));
        let package = match hir.kind(*callee) {
            ExpressionKind::Namespace {
                package: Some(package),
                ..
            } => Some(*package),
            _ => None,
        };
        let schemes = name
            .filter(|name| !(bare && hidden_by_prelude(db, name)))
            .and_then(|name| match package {
                Some(package) => stubs(db)?.namespace_schemes(package, &name),
                None => stubs(db)?.schemes.get(&name),
            });
        let overloads = schemes.filter(|schemes| schemes.len() > 1);
        if function.is_some() || overloads.is_some() {
            typed = Some((*callee, function, overloads, arguments, cursor_index));
            break;
        }
        // A call the checker types specially (`list`, or anything in quoted code such as an R6
        // class body) still has the one signature its stub declares.
        if let Some([scheme]) = schemes.map(Vec::as_slice) {
            return Some(single_signature(scheme_signature(
                db,
                scheme,
                arguments,
                hir,
                cursor_index,
            )));
        }
        if let Some(signature) = untyped_signature(
            db,
            position.item,
            *callee,
            arguments,
            cursor_index,
            installed,
        ) {
            return Some(single_signature(signature));
        }
    }
    let (callee, function, overloads, arguments, cursor_index) = typed?;

    // An overloaded stub name lists every candidate, even before a commitment: an incomplete call
    // matches none, which is exactly when a reader needs the shapes on offer.
    if let Some(schemes) = overloads {
        let mut signatures: Vec<SignatureData> = schemes
            .iter()
            .map(|scheme| scheme_signature(db, scheme, arguments, hir, cursor_index))
            .collect();
        let selected = check
            .editor()
            .selected_overloads
            .get(&callee)
            .copied()
            .unwrap_or(0);
        // The committed candidate renders instantiated with this call site's types.
        if let Some(function) = function
            && let Some(entry) = signatures.get_mut(selected)
        {
            *entry = scheme_signature(
                db,
                &TypeScheme::monomorphic(function),
                arguments,
                hir,
                cursor_index,
            );
        }
        return Some(SignatureHelp {
            active_signature: selected.min(signatures.len().saturating_sub(1)),
            signatures,
        });
    }

    let function = function?;
    // An open callee renders the scheme it instantiates rather than variables nothing binds.
    let naming = item_naming(db, position.item).as_ref();
    let scheme = if let Some(name) = callee_name(hir, callee)
        && naming.is_some_and(|naming| naming.non_locals.contains_key(&callee))
        && contains_inference_var(db, function)
        && let Some(files) = ProjectFiles::try_get(db)
        && let Some(scheme) = referenced_scheme(db, files, &name, (position.item, check), callee)
    {
        scheme
    } else {
        TypeScheme::monomorphic(function)
    };
    let mut signature = scheme_signature(db, &scheme, arguments, hir, cursor_index);
    if let Some(name) = callee_name(hir, callee)
        && naming.is_some_and(|naming| naming.non_locals.contains_key(&callee))
        && let Some(files) = ProjectFiles::try_get(db)
        && let Some(&definition) = package_definitions(db, files).get(&name)
        && let Some(node) = item_node(db, definition)
    {
        show_defaults(&mut signature, &formals_of(&node).unwrap_or_default());
    }
    Some(single_signature(signature))
}

/// The index of the argument the cursor is in. An empty argument (`f(a, , b)`) has no position
/// in the HIR, so the syntax tree counts the commas before the cursor. A piped value the HIR
/// adds as the first argument lies before the argument list and shifts the count by one; a
/// value piped into a `_` placeholder already holds that argument's place. `call` is relative to
/// the item, `offset` to the file.
fn argument_index_at(
    db: &dyn Db,
    item: Item<'_>,
    hir: &Module,
    call: TextRange,
    arguments: &[Argument],
    offset: TextSize,
) -> usize {
    let Some(node) = item_node(db, item) else {
        return 0;
    };
    let item_offset = node.text_range().start();
    let call = call + item_offset;
    let at_cursor = match node.covering_element(TextRange::empty(offset)) {
        SyntaxElement::Node(node) => Some(node),
        SyntaxElement::Token(token) => token.parent(),
    };
    // The outermost syntactic call inside the HIR call, which for `x |> f(y)` is `f(y)`.
    let Some(list) = at_cursor
        .into_iter()
        .flat_map(|node| node.ancestors())
        .filter(|ancestor| {
            ancestor.kind() == CALL_EXPR && call.contains_range(ancestor.text_range())
        })
        .last()
        .and_then(|call| call.children().find(|child| child.kind() == ARGUMENT_LIST))
    else {
        return 0;
    };
    let piped = usize::from(
        arguments
            .first()
            .and_then(|argument| argument.value)
            .is_some_and(|value| hir.range(value).end() + item_offset <= list.text_range().start()),
    );
    let commas = list
        .children_with_tokens()
        .filter(|element| element.kind() == COMMA && element.text_range().end() <= offset)
        .count();
    piped + commas
}

fn single_signature(signature: SignatureData) -> SignatureHelp {
    SignatureHelp {
        signatures: vec![signature],
        active_signature: 0,
    }
}

/// The signature of a call whose callee has no type: a method of an R6 class or a function
/// stored in a list, read from its definition, or a function of an installed package.
fn untyped_signature(
    db: &dyn Db,
    item: Item<'_>,
    callee: ExprId,
    arguments: &[Argument],
    cursor_index: usize,
    installed: &mut dyn Installed,
) -> Option<SignatureData> {
    let formals = untyped_formals(db, item, callee, installed)?;
    let hir = item_hir(db, item).as_ref()?;
    Some(formals_signature(&formals, arguments, hir, cursor_index))
}

/// The formals of an untyped callee, as [`untyped_signature`] finds them.
fn untyped_formals(
    db: &dyn Db,
    item: Item<'_>,
    callee: ExprId,
    installed: &mut dyn Installed,
) -> Option<Vec<Formal>> {
    let files = ProjectFiles::try_get(db)?;
    let hir = item_hir(db, item).as_ref()?;
    if matches!(hir.kind(callee), ExpressionKind::Field { .. }) {
        let (declaring, function) = fields::field_function(db, files, item, callee)?;
        return literal_formals(db, declaring, function);
    }
    let naming = item_naming(db, item).as_ref()?;
    match expression_target(db, files, item, naming, callee)? {
        Target::Package(target) => installed.formals(&target),
        // A stub name without a scheme (`list`, which the checker types itself) still has the
        // formals its package defines.
        Target::StubGlobal(name) => installed.formals(&library_target(db, name)),
        // A function in code the checker leaves untyped, such as R6's helpers that
        // `encapsulate({...})` evaluates elsewhere, still has the formals it was written with.
        target @ (Target::Global(_) | Target::Slot { .. }) => {
            let (declaring, function) = bound_function(db, files, &target, (item, callee))?;
            literal_formals(db, declaring, function)
        }
        _ => None,
    }
}

/// The formals of the function literal `function` in `item`, defaults as written.
fn literal_formals(db: &dyn Db, item: Item<'_>, function: ExprId) -> Option<Vec<Formal>> {
    let hir = item_hir(db, item).as_ref()?;
    let ExpressionKind::Function { parameters, .. } = hir.kind(function) else {
        return None;
    };
    let text = item_node(db, item)?.text().to_string();
    Some(
        hir[parameters]
            .iter()
            .map(|parameter| Formal {
                name: parameter.name.to_string(),
                default: parameter.default.and_then(|default| {
                    text.get(std::ops::Range::<usize>::from(hir.range(default)))
                        .map(str::to_owned)
                }),
            })
            .collect(),
    )
}

/// An untyped signature in R's own spelling, `fn(x, n = 1L, ...)`.
fn formals_signature(
    formals: &[Formal],
    arguments: &[Argument],
    hir: &Module,
    cursor_index: usize,
) -> SignatureData {
    let mut label = String::from("fn(");
    let mut parameters = Vec::with_capacity(formals.len());
    for (index, formal) in formals.iter().enumerate() {
        if index > 0 {
            label.push_str(", ");
        }
        let start = TextSize::of(label.as_str());
        label.push_str(&written_name(&formal.name));
        if let Some(default) = &formal.default {
            label.push_str(" = ");
            label.push_str(&one_line_default(default));
        }
        parameters.push(TextRange::new(start, TextSize::of(label.as_str())));
    }
    label.push(')');
    SignatureData {
        label,
        parameters,
        active_parameter: formals_active_parameter(formals, arguments, hir, cursor_index),
    }
}

/// R's matching for the cursor's argument: exact names first, then unique partial names and
/// unnamed arguments into open formals before `...`, with leftovers going to `...`.
fn active_parameter_for_formals(
    formal_names: &[&str],
    arguments: &[Argument],
    hir: &Module,
    cursor_index: usize,
) -> Option<usize> {
    if formal_names.is_empty() {
        return None;
    }
    let dots = formal_names.iter().position(|formal| *formal == "...");
    let before_dots = dots.unwrap_or(formal_names.len());
    let arg_count = arguments.len().max(cursor_index + 1);
    let arg_names: Vec<Option<Symbol>> = (0..arg_count)
        .map(|index| {
            arguments
                .get(index)
                .and_then(|argument| hir.argument_name(argument))
        })
        .collect();
    let matched = semantics::match_r_arguments(
        formal_names,
        arg_names.iter().map(|name| name.map(Symbol::as_str)),
        semantics::MatchMode::Partial,
    );
    let first_open = || (0..before_dots).find(|&slot| matched.formals[slot].is_none());
    let target = match matched.targets.get(cursor_index).copied() {
        Some(semantics::MatchedTarget::Formal(slot)) => Some(slot),
        Some(semantics::MatchedTarget::Dots) => dots,
        Some(semantics::MatchedTarget::Unmatched) | None => arg_names
            .get(cursor_index)
            .and_then(|name| *name)
            .and_then(|name| {
                formal_names
                    .iter()
                    .position(|formal| *formal == name.as_str() && *formal != "...")
            })
            .or_else(first_open)
            .or(dots),
    };
    Some(target.unwrap_or(formal_names.len() - 1))
}

fn formals_active_parameter(
    formals: &[Formal],
    arguments: &[Argument],
    hir: &Module,
    cursor_index: usize,
) -> Option<usize> {
    let formal_names: Vec<&str> = formals.iter().map(|formal| formal.name.as_str()).collect();
    active_parameter_for_formals(&formal_names, arguments, hir, cursor_index)
}

/// The formals of the first function definition in `node`.
fn formals_of(node: &SyntaxNode) -> Option<Vec<Formal>> {
    let parameters = node
        .descendants()
        .find(|node| node.kind() == FUNCTION_DEF)
        .and_then(|function| child_node(&function, PARAMETER_LIST))?;
    Some(
        parameters
            .children()
            .filter(|parameter| parameter.kind() == PARAMETER)
            .filter_map(|parameter| {
                let name = parameter
                    .children_with_tokens()
                    .filter_map(|element| element.into_token())
                    .find(|token| matches!(token.kind(), IDENT | DOTS))?;
                let has_default = parameter
                    .children_with_tokens()
                    .any(|element| element.kind() == EQ);
                Some(Formal {
                    name: name_text(name.text()).into_owned(),
                    default: has_default
                        .then(|| parameter.children().last())
                        .flatten()
                        .map(|default| default.text().to_string()),
                })
            })
            .collect(),
    )
}

/// A default written over several lines still fits the one-line label, and a long one is cut.
fn one_line_default(default: &str) -> String {
    let default = default.split_whitespace().collect::<Vec<_>>().join(" ");
    if default.chars().count() > DEFAULT_WIDTH {
        let cut: String = default.chars().take(DEFAULT_WIDTH).collect();
        format!("{cut}...")
    } else {
        default
    }
}

/// A long default is cut, since the label is one line in a popup.
const DEFAULT_WIDTH: usize = 24;

/// Rewrites an optional parameter `[name]: T` as `name: T = default` when the definition spells
/// its default, which tells a reader more than the brackets do.
fn show_defaults(signature: &mut SignatureData, defaults: &[Formal]) {
    if defaults.is_empty() {
        return;
    }
    let mut label = String::new();
    let mut parameters = Vec::new();
    let mut copied = 0;
    for span in &signature.parameters {
        let (start, end) = (usize::from(span.start()), usize::from(span.end()));
        let (Some(before), Some(part)) = (
            signature.label.get(copied..start),
            signature.label.get(start..end),
        ) else {
            return;
        };
        label.push_str(before);
        let rewritten = part.strip_prefix('[').and_then(|rest| {
            let (name, ty) = rest.split_once("]: ")?;
            let default = defaults
                .iter()
                .find(|formal| formal.name == name)?
                .default
                .as_deref()?;
            Some(format!("{name}: {ty} = {}", one_line_default(default)))
        });
        let at = TextSize::of(label.as_str());
        label.push_str(rewritten.as_deref().unwrap_or(part));
        parameters.push(TextRange::new(at, TextSize::of(label.as_str())));
        copied = end;
    }
    label.push_str(signature.label.get(copied..).unwrap_or_default());
    signature.label = label;
    signature.parameters = parameters;
}

pub(crate) fn callee_name(hir: &Module, callee: ExprId) -> Option<Symbol> {
    match hir.kind(callee) {
        ExpressionKind::NameRef(name) => Some(*name),
        ExpressionKind::Namespace { name, .. } => *name,
        _ => None,
    }
}

/// data.table's `.(...)`, which means `list(...)` inside a query's brackets: `.` is not bound
/// anywhere the code can see, and the call sits in an argument of a single-bracket index.
fn is_query_list(db: &dyn Db, item: Item<'_>, hir: &Module, call: ExprId, callee: ExprId) -> bool {
    let free = item_naming(db, item)
        .as_ref()
        .is_some_and(|naming| !naming.resolutions.contains_key(&callee));
    let call_range = hir.range(call);
    free && hir.expression_ids().any(|id| match hir.kind(id) {
        ExpressionKind::Index {
            double: false,
            arguments,
            ..
        } => hir[arguments].iter().any(|argument| {
            argument
                .value
                .is_some_and(|value| hir.range(value).contains_range(call_range))
        }),
        _ => false,
    })
}

/// A non-function declaration still occupies its slot, so the committed index stays aligned
/// with the declared set.
fn scheme_signature(
    db: &dyn Db,
    scheme: &TypeScheme<'_>,
    arguments: &[Argument],
    hir: &Module,
    cursor_index: usize,
) -> SignatureData {
    let mut renderer = TypeRenderer::default();
    let TyKind::Function(function) = scheme.body.kind(db) else {
        return SignatureData {
            label: renderer.render_scheme(db, scheme),
            parameters: Vec::new(),
            active_parameter: None,
        };
    };
    let prefix = renderer
        .render_binder_prefix(db, &scheme.binders)
        .map(|prefix| format!("{prefix} "))
        .unwrap_or_default();
    let (label, parameters) = render_signature(db, &mut renderer, prefix, function);
    let active_parameter =
        active_parameter(db, function, parameters.len(), arguments, hir, cursor_index);
    SignatureData {
        label,
        parameters,
        active_parameter,
    }
}

/// Past the cap the result is marked incomplete, so clients re-query as the prefix narrows.
pub const COMPLETION_LIMIT: usize = 128;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CompletionKind {
    Keyword,
    Variable,
    Function,
    Field,
    /// A tag name, completed after the `:` that starts a tag.
    Tag,
    Package,
}

/// Variant order is the ranking order among items of equal match quality.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CompletionSource {
    /// A parameter name of the call the cursor is an argument of, completed as `name = `.
    Argument,
    Local,
    Global,
    /// After project names: an empty or short prefix would otherwise lead with `break`.
    Keyword,
    Stdlib,
    Field,
    /// A package name, completed before the `::` that reads from it.
    Package,
    /// A name the project spells after `$`, `@` or `pkg::`, offered when the receiver's own
    /// names are unknown or after them.
    Spelled,
}

impl CompletionSource {
    /// Ranking classes: within one, more frequently spelled names come first. A name in scope
    /// in the enclosing function is the likeliest completion of a short prefix, ahead of the
    /// library names a whole project spells far more often, unless a `(` already follows the
    /// cursor: then the name is called, and most locals hold data, so they rank with the
    /// globals by use.
    fn group(self, called: bool) -> u8 {
        match self {
            CompletionSource::Argument => 0,
            CompletionSource::Local if !called => 1,
            CompletionSource::Local
            | CompletionSource::Global
            | CompletionSource::Keyword
            | CompletionSource::Stdlib
            | CompletionSource::Field
            | CompletionSource::Package => 2,
            CompletionSource::Spelled => 3,
        }
    }

    fn is_spelled_in_project(self) -> bool {
        matches!(
            self,
            CompletionSource::Local
                | CompletionSource::Global
                | CompletionSource::Package
                | CompletionSource::Spelled
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionItem {
    pub label: String,
    pub kind: CompletionKind,
    pub source: CompletionSource,
    pub detail: Option<String>,
    pub documentation: Option<String>,
    /// `None` for non-functions; drives the editor's call-snippet cursor placement.
    pub takes_arguments: Option<bool>,
}

impl CompletionItem {
    fn new(label: String, kind: CompletionKind, source: CompletionSource) -> Self {
        Self {
            label,
            kind,
            source,
            detail: None,
            documentation: None,
            takes_arguments: None,
        }
    }

    fn with_detail(mut self, detail: Option<String>) -> Self {
        self.detail = detail;
        self
    }

    fn with_doc(mut self, documentation: Option<String>) -> Self {
        self.documentation = documentation;
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletionResult {
    pub items: Vec<CompletionItem>,
    pub is_incomplete: bool,
}

pub fn completion(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<CompletionResult> {
    completion_with(db, files, file, offset, &mut ())
}

/// [`completion`] that also offers the argument names of a call into an installed package the
/// stubs do not declare, whose parameters `installed` reads from the package.
pub fn completion_with(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
    installed: &mut dyn Installed,
) -> Option<CompletionResult> {
    let (_, query) = completion_context(file.text(db), offset)?;
    let root = semantics::parse(db, file).syntax_node();
    // A word the annotation follows with no space, as in `total#: double`, is no part of it.
    if annotation_at(&root, offset).is_some_and(|region| region.text_range().start() < offset) {
        return annotation_completion(db, files, file, &query);
    }
    match inline_type_start(&root, offset) {
        Some(InlineTypeStart::Annotation) => {
            return annotation_completion(db, files, file, &query);
        }
        Some(InlineTypeStart::Operand) => {
            let types = annotation_completion(db, files, file, &query);
            if query.is_empty() {
                return types;
            }
            let values = value_completion(db, files, file, offset, installed);
            return types_before_values(types, values);
        }
        None => {}
    }
    value_completion(db, files, file, offset, installed)
}

/// The types a word may name, then the values it may name.
fn types_before_values(
    types: Option<CompletionResult>,
    values: Option<CompletionResult>,
) -> Option<CompletionResult> {
    let (mut result, values) = match (types, values) {
        (Some(types), Some(values)) => (types, values),
        (types, values) => return types.or(values),
    };
    let labels: HashSet<String> = result.items.iter().map(|item| item.label.clone()).collect();
    result.is_incomplete |= values.is_incomplete;
    result.items.extend(
        values
            .items
            .into_iter()
            .filter(|item| !labels.contains(&item.label)),
    );
    Some(result)
}

fn value_completion(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
    installed: &mut dyn Installed,
) -> Option<CompletionResult> {
    let (context, query) = completion_context(file.text(db), offset)?;
    let root = semantics::parse(db, file).syntax_node();
    // R value names never resolve inside string content; only record-field subscripts complete
    // there. A string still being typed (`x[["al`) ends at its line break, so the cursor at its
    // end is inside it.
    if let Some(string_token) = root
        .descendants_with_tokens()
        .filter_map(SyntaxElement::into_token)
        .find(|token| {
            let range = token.text_range();
            token.kind() == STRING
                && range.start() < offset
                && (offset < range.end()
                    || offset == range.end() && !is_closed_string(token.text()))
        })
    {
        return string_subscript_completion(db, file, offset, &string_token);
    }

    let usage = Usage::of(db, files, file, offset);
    if let Some(items) = tag_completions(db, files, file, offset, &query) {
        return finish_completions(items, &query, &usage, false, &|_| false);
    }
    if let Some(items) = pattern_completions(db, file, offset, &query) {
        return finish_completions(items, &query, &usage, false, &|_| false);
    }
    if let Some(items) = literal_field_completions(db, file, offset, &query) {
        return finish_completions(items, &query, &usage, false, &|_| false);
    }

    // Resolving a scheme can type-check its item, so call shapes are filled in only for the
    // globals that survive truncation, not for every global that matches the query.
    let mut globals: Vec<(&str, Option<Item<'_>>)> = Vec::new();
    let items = match context {
        CompletionContext::Field => {
            spelled_completions(db, files, &query, AT_EXPR, CompletionSource::Spelled)
        }
        CompletionContext::Item => dollar_completions(db, files, file, offset, &query),
        CompletionContext::Namespace { package } => {
            namespace_completions(db, files, &package, &query, installed)
        }
        CompletionContext::MaybeNamespace => return None,
        CompletionContext::Default => {
            let case_sensitive = query_is_case_sensitive(&query);
            // Keywords are prefix-completed only: no one searches for `function` by typing `con`.
            let mut items: Vec<CompletionItem> = KEYWORDS
                .iter()
                .filter(|(keyword, _)| prefix_under_case(keyword, &query, case_sensitive))
                .map(|(keyword, _)| {
                    CompletionItem::new(
                        (*keyword).to_owned(),
                        CompletionKind::Keyword,
                        CompletionSource::Keyword,
                    )
                })
                .collect();
            items.extend(frame_query_completions(db, file, offset, &query));
            items.extend(argument_name_completions(
                db, file, offset, &query, installed,
            ));
            items.extend(package_completions(db, files, &query));
            if let Some(position) = typing_position(db, file, offset)
                && let Some(naming) = item_naming(db, position.item)
                && let Some(node) = item_node(db, position.item)
            {
                let item_offset = node.text_range().start();
                items.extend(
                    naming
                        .bindings
                        .values()
                        .filter(|info| {
                            info.kind != BindingKind::TopLevel
                                && binding_visible_at(
                                    &node,
                                    info.range.start() + item_offset,
                                    offset,
                                )
                                && search_match(&info.name, &query).is_some()
                        })
                        .map(|info| {
                            CompletionItem::new(
                                info.name.to_string(),
                                CompletionKind::Variable,
                                CompletionSource::Local,
                            )
                        }),
                );
            }
            for &project_file in files.files(db) {
                for global in global_names(db, project_file) {
                    if search_match(&global.name, &query).is_none() {
                        continue;
                    }
                    globals.push((global.name.as_str(), global.item));
                    let kind = match global.item {
                        Some(_) => {
                            if global.is_function {
                                CompletionKind::Function
                            } else {
                                CompletionKind::Variable
                            }
                        }
                        None => CompletionKind::Variable,
                    };
                    items.push(CompletionItem::new(
                        global.name.clone(),
                        kind,
                        CompletionSource::Global,
                    ));
                }
            }
            // A project global outranks a same-named stub at deduplication, mirroring resolution.
            if let Some(library) = stubs(db) {
                let documentation = |name: Symbol| {
                    library
                        .exports_by_namespace
                        .iter()
                        .find(|(_, names)| names.contains(name))
                        .map(|(namespace, _)| {
                            let origin = format!("From the `{namespace}` package.");
                            match library.documentation.get(name) {
                                Some(text) => format!("{text}\n\n{origin}"),
                                None => origin,
                            }
                        })
                };
                items.extend(
                    library
                        .schemes
                        .iter()
                        .filter(|(name, _)| {
                            search_match(name, &query).is_some()
                                && !outside_prelude(db, library, name)
                        })
                        .filter_map(|(name, schemes)| {
                            Some(
                                scheme_completion(db, name.as_str().to_owned(), schemes.first()?)
                                    .with_doc(documentation(name)),
                            )
                        }),
                );
                // Manifest-only exports complete untyped. Non-syntactic names are skipped: a bare
                // reference needs backticks, so inserting the raw name changes the syntax.
                items.extend(
                    library
                        .known_exports
                        .iter()
                        .filter(|name| {
                            !library.schemes.contains_key(*name)
                                && is_syntactic_name(name)
                                && search_match(name, &query).is_some()
                                && !outside_prelude(db, library, name)
                        })
                        .map(|name| {
                            CompletionItem::new(
                                name.as_str().to_owned(),
                                CompletionKind::Variable,
                                CompletionSource::Stdlib,
                            )
                            .with_doc(documentation(name))
                        }),
                );
            }
            for package in installed_search_path(db) {
                if let Some(exports) = installed.exports(&package) {
                    items.extend(installed_completions(&package, &exports, &query));
                }
            }
            items
        }
    };

    let called = file.text(db).get(usize::from(offset)..).and_then(|rest| {
        rest.trim_start_matches(|character: char| {
            character.is_alphanumeric() || matches!(character, '.' | '_')
        })
        .chars()
        .next()
    }) == Some('(');
    let expected = expected_type(db, file, offset);
    let global_items: HashMap<&str, Option<Item<'_>>> = match expected {
        Some(_) => {
            let mut first_writers = HashMap::with_capacity(globals.len());
            for &(name, item) in &globals {
                first_writers.entry(name).or_insert(item);
            }
            first_writers
        }
        None => HashMap::new(),
    };
    let mismatches = |item: &CompletionItem| {
        let Some(expected) = expected else {
            return false;
        };
        let name = item.label.trim_matches('`');
        let candidates: Vec<Ty<'_>> = match item.source {
            CompletionSource::Global => match global_items.get(name) {
                Some(Some(item)) => vec![global_scheme(db, *item).body],
                _ => return false,
            },
            CompletionSource::Stdlib => {
                match stubs(db).and_then(|library| library.schemes.get(name)) {
                    Some(schemes) => schemes.iter().map(|scheme| scheme.body).collect(),
                    None => return false,
                }
            }
            _ => return false,
        };
        // A name is pushed down only when no reading of it fits: no overload, and for a function
        // neither the function itself nor, since accepting it writes the call, its result.
        candidates
            .iter()
            .all(|&candidate| match candidate.kind(db) {
                // An inferred result is how the body happens to end, too loose to rule a name out.
                TyKind::Function(function) if function.inferred => false,
                TyKind::Function(function) => {
                    type_mismatch(db, function.ret, expected)
                        && (called || type_mismatch(db, candidate, expected))
                }
                _ if called => false,
                _ => type_mismatch(db, candidate, expected),
            })
    };
    let mut result = finish_completions(items, &query, &usage, called, &mismatches)?;
    let mut unresolved: HashMap<&str, usize> = result
        .items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.source == CompletionSource::Global)
        .map(|(index, item)| (item.label.as_str(), index))
        .collect();
    let mut shapes = Vec::new();
    // The first writer in project order is the one deduplication kept, and a statement writer
    // (no item) has no call shape, so it must still claim its name ahead of a later function.
    for (name, item) in globals {
        if let Some(index) = unresolved.remove(name)
            && let Some(item) = item
        {
            shapes.push((index, scheme_takes_arguments(db, &global_scheme(db, item))));
        }
    }
    for (index, takes_arguments) in shapes {
        if let Some(item) = result.items.get_mut(index) {
            item.takes_arguments = takes_arguments;
        }
    }
    Some(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CodeActionKind {
    IfUnknownToTrust,
    RemoveUnusedAssignment,
    /// Dot-names are exempt from the unused check.
    PrefixDot,
    InsertInferredAnnotation,
    /// The whole-file source action covering every eligible binding.
    AddMissingAnnotations,
    /// The mechanical fix a diagnostic carries, such as a suggested spelling. Only a safe fix
    /// is what an editor's "fix" shortcut may apply without a look.
    DiagnosticFix(Applicability),
    /// Every safe fix in the file at once, as `ry check --fix` applies them in one pass.
    FixAll,
    /// One data.table form rewritten as DataFrame code.
    MigrateDataTable,
    /// Every data.table form in the file, as `ry migrate data-table` rewrites it.
    MigrateDataTableFile,
    /// Makes an unresolved name reach the package that exports it: `pkg::` before the name, or
    /// in a script a `library(pkg)` call.
    ImportName,
    ExtractVariable,
    ExtractFunction,
    InlineVariable,
    /// Moves a binding's or function's types between a `#:` comment and inline syntax.
    ConvertAnnotation,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextEdit {
    pub range: TextRange,
    pub replacement: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeAction {
    pub title: String,
    pub kind: CodeActionKind,
    pub edits: Vec<TextEdit>,
}

impl CodeAction {
    pub(crate) fn new(
        title: impl Into<String>,
        kind: CodeActionKind,
        edits: Vec<TextEdit>,
    ) -> Self {
        Self {
            title: title.into(),
            kind,
            edits,
        }
    }

    pub(crate) fn single(
        title: impl Into<String>,
        kind: CodeActionKind,
        range: TextRange,
        replacement: impl Into<String>,
    ) -> Self {
        Self::new(
            title,
            kind,
            vec![TextEdit {
                range,
                replacement: replacement.into(),
            }],
        )
    }
}

/// All edits are computed eagerly, with no resolve round-trip.
pub fn code_actions(db: &dyn Db, file: SourceFile, viewport: TextRange) -> Vec<CodeAction> {
    let text = file.text(db);
    let mut actions = Vec::new();

    let root = semantics::parse(db, file).syntax_node();
    for annotation in root.descendants().filter(|node| {
        matches!(node.kind(), ANNOTATION | TYPE_ASCRIPTION)
            && ranges_overlap(node.text_range(), viewport)
    }) {
        for directive in annotation
            .descendants()
            .filter(|node| node.kind() == ANNOTATION_DIRECTIVE)
        {
            if directive_name(&directive).as_deref() == Some("if-unknown")
                && let Some(at) = child_token(&directive, AT)
            {
                actions.push(CodeAction::single(
                    "Replace `@if-unknown` with `@trust`",
                    CodeActionKind::IfUnknownToTrust,
                    TextRange::at(at.text_range().start(), TextSize::of("@if-unknown")),
                    "@trust",
                ));
            }
        }
    }

    for &item in item_tree(db, file) {
        let Some(node) = item_node(db, item) else {
            continue;
        };
        let item_offset = node.text_range().start();
        let Some(naming) = item_naming(db, item) else {
            continue;
        };
        let Some(hir) = item_hir(db, item) else {
            continue;
        };

        for unused in &naming.extras().unused_assignments {
            let target_range = unused.range + item_offset;
            if !ranges_overlap(target_range, viewport) {
                continue;
            }
            let Some(assign_range) = hir.expressions().find_map(|expression| {
                let ExpressionKind::Assign { target, .. } = &expression.kind else {
                    return None;
                };
                (hir.range(*target) == unused.range || expression.range == unused.range)
                    .then_some(trim_trailing_trivia(text, expression.range + item_offset))
            }) else {
                continue;
            };
            actions.push(CodeAction::single(
                format!("Remove unused assignment of `{}`", unused.name),
                CodeActionKind::RemoveUnusedAssignment,
                removal_range(text, assign_range),
                "",
            ));
            actions.push(CodeAction::single(
                format!("Prefix `{}` with `.` to keep it", unused.name),
                CodeActionKind::PrefixDot,
                TextRange::empty(target_range.start()),
                ".",
            ));
        }
    }
    let annotations = inferred_annotations(db, file);
    for annotation in annotations
        .iter()
        .filter(|annotation| ranges_overlap(annotation.range, viewport))
    {
        actions.push(CodeAction::new(
            annotation.title(),
            CodeActionKind::InsertInferredAnnotation,
            annotation.edits.clone(),
        ));
    }
    let all_annotation_edits: Vec<TextEdit> = annotations
        .into_iter()
        .filter(InferredAnnotation::in_whole_file)
        .flat_map(|annotation| annotation.edits)
        .collect();
    if !all_annotation_edits.is_empty() {
        actions.push(CodeAction::new(
            "Add inferred type annotations for the whole file",
            CodeActionKind::AddMissingAnnotations,
            all_annotation_edits,
        ));
    }

    let rewrites = data_table_rewrites(db, file);
    for rewrite in rewrites
        .iter()
        .filter(|rewrite| ranges_overlap(rewrite.range, viewport))
    {
        actions.push(CodeAction::single(
            rewrite.title,
            CodeActionKind::MigrateDataTable,
            rewrite.range,
            rewrite.standalone.clone(),
        ));
    }
    // Listed only where the cursor offers a rewrite, and only when it does more than that one.
    let file_edits: Vec<TextEdit> = rewrites
        .iter()
        .filter_map(|rewrite| {
            Some(TextEdit {
                range: rewrite.range,
                replacement: rewrite.replacement.clone()?,
            })
        })
        .collect();
    if file_edits.len() > 1
        && rewrites
            .iter()
            .any(|rewrite| ranges_overlap(rewrite.range, viewport))
    {
        actions.push(CodeAction::new(
            "Rewrite all data.table code in the file as DataFrame code",
            CodeActionKind::MigrateDataTableFile,
            file_edits,
        ));
    }

    actions
}

/// The quick fixes of the findings that touch `viewport`. The caller passes the findings it
/// publishes, so a suppressed or disabled finding offers no fix.
pub fn diagnostic_fixes(diagnostics: &[Diagnostic], viewport: TextRange) -> Vec<CodeAction> {
    diagnostics
        .iter()
        .filter(|diagnostic| ranges_overlap(diagnostic.range, viewport))
        .filter_map(|diagnostic| {
            let fix = diagnostic.fix.as_ref()?;
            Some(CodeAction::single(
                fix.title.clone(),
                CodeActionKind::DiagnosticFix(fix.applicability),
                fix.range,
                fix.replacement.clone(),
            ))
        })
        .collect()
}

/// Whether a finding offers a quick fix: its own mechanical fix, or for an unresolved name the
/// imports [`import_fixes`] finds.
pub fn has_quick_fix(diagnostic: &Diagnostic) -> bool {
    diagnostic.fix.is_some() || diagnostic.code == "unresolved"
}

/// Most packages an unresolved name offers imports from; more would bury the list.
const IMPORT_CANDIDATES: usize = 3;

/// For each unresolved-name finding that touches `viewport` whose name a package exports, the
/// edits that reach that package. A stub package is found by its declarations; a package
/// without stubs is found among the installed packages the project already uses, which
/// `installed` lists the exports of. The caller passes the findings it publishes, as for
/// [`diagnostic_fixes`].
pub fn import_fixes(
    db: &dyn Db,
    file: SourceFile,
    diagnostics: &[Diagnostic],
    viewport: TextRange,
    installed: &mut dyn Installed,
) -> Vec<CodeAction> {
    let exporting = StubSources::try_get(db).map(|sources| &exporting_namespaces(db, sources).0);
    let mut used_packages: Option<Vec<String>> = None;
    let text = file.text(db);
    let mut actions = Vec::new();
    for diagnostic in diagnostics.iter().filter(|diagnostic| {
        // A missing column is a typo in the data, not a missing import, so qualifying it as a
        // package function would change what the expression means.
        diagnostic.code == "unresolved"
            && !diagnostic.message.contains("has no column")
            && ranges_overlap(diagnostic.range, viewport)
    }) {
        let Some(name) = text
            .get(std::ops::Range::<usize>::from(diagnostic.range))
            .map(|spelled| spelled.trim_matches('`'))
            .filter(|name| !name.is_empty() && !name.contains([':', '$', '@']))
        else {
            continue;
        };
        let packages: Vec<String> = match exporting.and_then(|exporting| exporting.get(name)) {
            Some(packages) => packages
                .iter()
                .filter(|package| !NATIVE_NAMESPACES.contains(&package.as_str()))
                .take(IMPORT_CANDIDATES)
                .cloned()
                .collect(),
            None => used_packages
                .get_or_insert_with(|| installed_used_packages(db))
                .iter()
                .filter(|package| {
                    installed
                        .exports(package)
                        .is_some_and(|exports| exports.iter().any(|export| export == name))
                })
                .take(IMPORT_CANDIDATES)
                .cloned()
                .collect(),
        };
        for package in &packages {
            actions.push(CodeAction::single(
                format!("Qualify as `{package}::{name}`"),
                CodeActionKind::ImportName,
                TextRange::empty(diagnostic.range.start()),
                format!("{package}::"),
            ));
            // A package declares its imports in NAMESPACE, which a `library` call would bypass.
            if *file.kind(db) != DocumentKind::Package {
                let (position, line_break) =
                    library_call_position(db, file, diagnostic.range.start());
                actions.push(CodeAction::single(
                    format!("Add `library({package})`"),
                    CodeActionKind::ImportName,
                    TextRange::empty(position),
                    format!("{line_break}library({package})\n"),
                ));
            }
        }
    }
    actions
}

/// The packages without stubs that the project already depends on, attaches, or reads with
/// `::`, sorted: where an unresolved name most plausibly comes from, and few enough that
/// reading each one's installed exports stays cheap.
fn installed_used_packages(db: &dyn Db) -> Vec<String> {
    let mut packages: BTreeSet<String> = BTreeSet::new();
    if let Some(metadata) = PackageMetadata::try_get(db) {
        packages.extend(metadata.dependencies(db).iter().cloned());
        packages.extend(
            metadata
                .imports(db)
                .iter()
                .map(|(package, _)| package.clone()),
        );
        packages.extend(metadata.attached(db).iter().cloned());
    }
    if let Some(files) = ProjectFiles::try_get(db) {
        for &project_file in files.files(db) {
            packages.extend(
                spelled_names(db, project_file)
                    .namespace
                    .iter()
                    .map(|(package, _)| package.clone()),
            );
        }
    }
    let library = stubs(db);
    packages
        .into_iter()
        .filter(|package| {
            !is_own_package(db, package)
                && !library.is_some_and(|library| library.knows_namespace(package))
        })
        .collect()
}

/// Where a new `library` call goes: after the last top-level `library` or `require` call
/// before the use, so attachments stay together and run first, or else at the start of the
/// file. The second value is the line break to write first, when that call ends the file.
fn library_call_position(
    db: &dyn Db,
    file: SourceFile,
    use_start: TextSize,
) -> (TextSize, &'static str) {
    let root = semantics::parse(db, file).syntax_node();
    let text = file.text(db);
    root.children()
        .filter(|statement| {
            statement.kind() == CALL_EXPR
                && statement.text_range().end() <= use_start
                && statement.first_child().is_some_and(|callee| {
                    matches!(
                        callee.text().to_string().as_str(),
                        "library" | "require" | "requireNamespace"
                    )
                })
        })
        .last()
        .and_then(|statement| {
            // The new line starts after the newline that ends the call's line.
            let end = usize::from(statement.text_range().end());
            let position = match text.get(end..)?.find('\n') {
                Some(index) => (end + index + 1, ""),
                None => (text.len(), "\n"),
            };
            Some((TextSize::try_from(position.0).ok()?, position.1))
        })
        .unwrap_or_default()
}

/// `None` when the file has no safe fix. Overlapping fixes keep the first, so a fix this pass
/// leaves out shows up again once the edit lands.
pub fn fix_all(diagnostics: &[Diagnostic]) -> Option<CodeAction> {
    let fixes = applicable_fixes(diagnostics, false);
    if fixes.is_empty() {
        return None;
    }
    Some(CodeAction {
        title: "Apply all safe fixes".to_owned(),
        kind: CodeActionKind::FixAll,
        edits: fixes
            .into_iter()
            .map(|fix| TextEdit {
                range: fix.range,
                replacement: fix.replacement.clone(),
            })
            .collect(),
    })
}

/// A binding or a lambda argument with no annotation whose inferred type can be written down,
/// and the edits that write it: one `#:` line, or with inline annotations on, the types at
/// their inline places.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InferredAnnotation {
    /// The binding's name, or for a lambda the function it is passed to.
    pub name: String,
    /// The binding's whole statement, or the lambda.
    pub range: TextRange,
    pub site: AnnotationSite,
    pub edits: Vec<TextEdit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AnnotationSite {
    TopLevel,
    /// A binding inside a function body, which inference types well enough unannotated.
    Local,
    /// A function literal passed as an argument, typed by the callee's parameter.
    Argument,
}

impl InferredAnnotation {
    /// Whether "annotate the whole file" writes it: a local's type follows from its function's.
    pub fn in_whole_file(&self) -> bool {
        self.site != AnnotationSite::Local
    }

    pub fn title(&self) -> String {
        match self.site {
            AnnotationSite::Argument => format!(
                "Add the inferred signature of the function passed to `{}`",
                self.name
            ),
            AnnotationSite::TopLevel | AnnotationSite::Local => {
                format!("Add inferred type annotation for `{}`", self.name)
            }
        }
    }
}

/// Every binding in `file` that an inferred annotation would type. A statement typed inline, or
/// by a `#:` block that survived, needs no second annotation, and neither does a value that
/// already spells its type.
pub fn inferred_annotations(db: &dyn Db, file: SourceFile) -> Vec<InferredAnnotation> {
    let text = file.text(db);
    let inline = inline_annotations_enabled(db);
    let mut annotations = Vec::new();
    for &item in item_tree(db, file) {
        let (Some(node), Some(hir), Some(check)) = (
            item_node(db, item),
            item_hir(db, item),
            item_check(db, item),
        ) else {
            continue;
        };
        let item_offset = node.text_range().start();
        let annotated = item_annotation_syntax(db, item)
            .is_some_and(|annotation| block_refusal(&annotation.syntax_node()).is_none())
            || statement_inline_site(&node).is_some();
        let annotated_expressions: BTreeSet<ExprId> = item_annotations(db, item)
            .expressions
            .iter()
            .map(|(id, _)| *id)
            .collect();
        // A binding's annotation belongs to a statement: inside a call's arguments
        // `x: T <- 1` does not parse, and a `#:` block there types the argument, not a binding.
        let statements: BTreeSet<ExprId> = hir
            .root
            .into_iter()
            .chain(
                hir.expressions()
                    .flat_map(|expression| match &expression.kind {
                        ExpressionKind::Block { statements } => hir[statements].to_vec(),
                        _ => Vec::new(),
                    }),
            )
            .collect();
        for (index, expression) in hir.expressions().enumerate() {
            // `<<-` writes a binding outside this scope, which an annotation here cannot type.
            let ExpressionKind::Assign {
                spelling: AssignSpelling::Local | AssignSpelling::Equals,
                target,
                value,
            } = &expression.kind
            else {
                continue;
            };
            let ExpressionKind::NameRef(name) = &hir.kind(*target) else {
                continue;
            };
            let id = ExprId::new(index);
            if !statements.contains(&id) {
                continue;
            }
            let is_root = hir.root == Some(id);
            if (is_root && annotated)
                || annotated_expressions.contains(&id)
                || spells_its_type(hir, &node, *value)
            {
                continue;
            }
            let range = expression.range + item_offset;
            let start = usize::from(range.start());
            let line_start = text[..start.min(text.len())]
                .rfind('\n')
                .map_or(0, |at| at + 1);
            let Some(indentation) = text
                .get(line_start..start)
                .filter(|indentation| indentation.trim().is_empty())
            else {
                continue;
            };
            let Some(scheme) = inferred_scheme(db, check, id, *value, is_root) else {
                continue;
            };
            // A signature's `T` is in scope for the body only where the signature is written.
            if !is_root && !annotated && contains_rigid(scheme.body) {
                continue;
            }
            let target_range = hir.range(*target) + item_offset;
            let value_range = hir.range(*value) + item_offset;
            let inline_edits = inline
                .then(|| inline_annotation_edits(db, &node, &scheme, target_range, value_range))
                .flatten();
            let edits = inline_edits.unwrap_or_else(|| {
                let outer = if is_root {
                    &[][..]
                } else {
                    item_binders(check)
                };
                let label = renderer_within(db, outer, scheme.body).render_scheme(db, &scheme);
                vec![TextEdit {
                    range: TextRange::empty(TextSize::from(line_start as u32)),
                    replacement: format!("{indentation}#: {label}\n"),
                }]
            });
            annotations.push(InferredAnnotation {
                name: name.as_str().to_owned(),
                range,
                site: if is_root {
                    AnnotationSite::TopLevel
                } else {
                    AnnotationSite::Local
                },
                edits,
            });
        }
        annotations.extend(lambda_annotations(db, &node, hir, check, text, inline));
    }
    annotations
}

/// The signatures of the function literals passed as arguments in `item_node` that write no
/// type at all, when every one of their types is determined: by the parameter the lambda is
/// passed to, or by its body.
fn lambda_annotations<'db>(
    db: &'db dyn Db,
    item_node: &SyntaxNode,
    hir: &Module,
    check: &ItemCheck<'db>,
    text: &str,
    inline: bool,
) -> Vec<InferredAnnotation> {
    let item_offset = item_node.text_range().start();
    let mut annotations = Vec::new();
    for function_def in item_node
        .descendants()
        .filter(|node| node.kind() == FUNCTION_DEF)
    {
        let Some(argument) = function_def
            .parent()
            .filter(|parent| argument_value(parent).as_ref() == Some(&function_def))
        else {
            continue;
        };
        let writes_a_type = attached_annotation(&function_def).is_some()
            || function_def.descendants().any(|node| {
                matches!(
                    node.kind(),
                    TYPE_ASCRIPTION | RETURN_TYPE | TYPE_BINDER_LIST
                ) && node
                    .ancestors()
                    .find(|ancestor| ancestor.kind() == FUNCTION_DEF)
                    == Some(function_def.clone())
            });
        if writes_a_type {
            continue;
        }
        let Some(callee) = argument
            .parent()
            .and_then(|list| list.parent())
            .filter(|call| call.kind() == CALL_EXPR)
            .and_then(|call| call.first_child())
        else {
            continue;
        };
        let range = function_def.text_range();
        let Some(relative) = range.checked_sub(item_offset) else {
            continue;
        };
        let Some(id) = hir
            .ranges()
            .enumerate()
            .map(|(index, candidate)| (ExprId::new(index), candidate))
            .find(|&(id, candidate)| {
                candidate == relative && matches!(hir.kind(id), ExpressionKind::Function { .. })
            })
            .map(|(id, _)| id)
        else {
            continue;
        };
        let Some(&ty) = check.editor().expression_types.get(&id) else {
            continue;
        };
        let ty = without_impossible_vectors(db, ty);
        if !matches!(ty.kind(db), TyKind::Function(_)) || !is_hintable(db, ty, false) {
            continue;
        }
        let scheme = TypeScheme::monomorphic(ty);
        let inline_edits = inline
            .then(|| inline_annotation_edits(db, item_node, &scheme, range, range))
            .flatten();
        let edits = match inline_edits {
            Some(edits) => edits,
            // A `#:` line needs the argument to start its own line.
            None => {
                let start = usize::from(argument.text_range().start());
                let line_start = text[..start.min(text.len())]
                    .rfind('\n')
                    .map_or(0, |at| at + 1);
                let Some(indentation) = text
                    .get(line_start..start)
                    .filter(|indentation| indentation.trim().is_empty())
                else {
                    continue;
                };
                let label = TypeRenderer::default().render_scheme(db, &scheme);
                vec![TextEdit {
                    range: TextRange::empty(TextSize::from(line_start as u32)),
                    replacement: format!("{indentation}#: {label}\n"),
                }]
            }
        };
        annotations.push(InferredAnnotation {
            name: callee.text().to_string(),
            range,
            site: AnnotationSite::Argument,
            edits,
        });
    }
    annotations
}

/// The inline spelling of `scheme` for the binding `target <- value`: the types go into a
/// function literal's own header when the value is one, and after the name otherwise. `None`
/// when the binding has no inline place for them, such as a right assignment, a quoted name, or
/// a generic type on a value that is not a function literal, or a formal that is optional with
/// no default; the caller then writes a `#:` line.
fn inline_annotation_edits<'db>(
    db: &'db dyn Db,
    item_node: &SyntaxNode,
    scheme: &TypeScheme<'db>,
    target_range: TextRange,
    value_range: TextRange,
) -> Option<Vec<TextEdit>> {
    if target_range.start() > value_range.start() {
        return None;
    }
    let mut renderer = TypeRenderer::default();
    let function_def = item_node
        .descendants()
        .find(|node| node.kind() == FUNCTION_DEF && node.text_range() == value_range);
    let (Some(function_def), TyKind::Function(function)) = (function_def, scheme.body.kind(db))
    else {
        let target = item_node
            .descendants_with_tokens()
            .filter_map(|element| element.into_token())
            .find(|token| token.kind() == IDENT && token.text_range() == target_range)?;
        if !scheme.binders.is_empty() || target.text().starts_with('`') {
            return None;
        }
        return Some(vec![TextEdit {
            range: TextRange::empty(target.text_range().end()),
            replacement: format!(": {}", renderer.render(db, scheme.body)),
        }]);
    };
    let keyword = function_def
        .children_with_tokens()
        .filter_map(|element| element.into_token())
        .find(|token| matches!(token.kind(), FUNCTION_KW | BACKSLASH))?;
    let parameter_list = function_def
        .children()
        .find(|node| node.kind() == PARAMETER_LIST)?;
    let mut edits = Vec::new();
    if let Some(binders) = renderer.render_binder_prefix(db, &scheme.binders) {
        edits.push(TextEdit {
            range: TextRange::empty(keyword.text_range().end()),
            replacement: binders,
        });
    }
    for parameter in parameter_list
        .children()
        .filter(|node| node.kind() == PARAMETER)
    {
        let name = parameter.first_token()?;
        let ty = match name.kind() {
            DOTS => function.variadic.as_ref()?.element,
            _ => {
                let named = function
                    .named
                    .iter()
                    .find(|named| named.name.text(db) == name.text())?;
                // Inline syntax spells an optional formal only through its default, so one that
                // is optional because the body may never read it needs the `#:` form's `[name]`.
                let has_default = parameter
                    .children_with_tokens()
                    .any(|element| element.kind() == EQ);
                if named.optional && !has_default {
                    return None;
                }
                named.ty
            }
        };
        edits.push(TextEdit {
            range: TextRange::empty(name.text_range().end()),
            replacement: format!(": {}", renderer.render(db, ty)),
        });
    }
    edits.push(TextEdit {
        range: TextRange::empty(parameter_list.text_range().end()),
        replacement: format!(" -> {}", renderer.render(db, function.ret)),
    });
    Some(edits)
}

fn ranges_overlap(left: TextRange, right: TextRange) -> bool {
    left.start() <= right.end() && right.start() <= left.end()
}

/// Whole lines, trailing newline included, when the assignment is alone on them.
fn removal_range(text: &str, range: TextRange) -> TextRange {
    let start = usize::from(range.start()).min(text.len());
    let end = usize::from(range.end()).min(text.len());
    let line_start = text[..start].rfind('\n').map_or(0, |at| at + 1);
    let line_end = text[end..].find('\n').map_or(text.len(), |at| end + at);
    let alone = text[line_start..start].trim().is_empty() && text[end..line_end].trim().is_empty();
    if !alone {
        return range;
    }
    let with_newline = if line_end < text.len() {
        line_end + 1
    } else {
        line_end
    };
    TextRange::new(
        TextSize::from(line_start as u32),
        TextSize::from(with_newline as u32),
    )
}

pub fn type_definition(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<DefinitionTarget> {
    let position = position_in_item(db, file, offset)?;
    let check = item_check(db, position.item)?;
    let ty = position
        .expressions_at()
        .into_iter()
        .find_map(|id| check.editor().expression_types.get(&id).copied())?;
    let name = match *ty.kind(db) {
        TyKind::Named(name, _) => name.text(db),
        // A `data.frame{...}` is its class with the columns known.
        TyKind::Frame(kind, _, _) => kind.class()?,
        _ => return None,
    };
    type_name_definition(db, files, name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DocumentSymbolKind {
    Function,
    Value,
    TypeDefinition,
    AliasDefinition,
    S4Class,
    S4Generic,
    S4Method,
    R6Class,
    R6Method,
    /// A non-function R6 member, or an `active` binding.
    R6Field,
    /// A slot of an S4 class, from `representation(...)` or `slots =`.
    S4Slot,
    /// A tag of a type definition's union.
    Tag,
    /// An RStudio-style section header (`# Title ----`) and what follows it.
    Section,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentSymbol {
    pub name: String,
    pub kind: DocumentSymbolKind,
    pub detail: Option<String>,
    pub range: TextRange,
    pub selection: TextRange,
    /// R6 class members, S4 slots, a type definition's tags, functions defined inside a function,
    /// and the contents of a section.
    pub children: Vec<DocumentSymbol>,
}

impl DocumentSymbol {
    fn leaf(
        name: String,
        kind: DocumentSymbolKind,
        detail: Option<String>,
        range: TextRange,
        selection: TextRange,
    ) -> Self {
        Self {
            name,
            kind,
            detail,
            range,
            selection,
            children: Vec::new(),
        }
    }
}

/// Includes `@type`/`@alias` declarations, which live in `#:` comments outside the item tree.
pub fn document_symbols(db: &dyn Db, file: SourceFile) -> Vec<DocumentSymbol> {
    let mut symbols = Vec::new();
    for &item in item_tree(db, file) {
        let Some(node) = item_node(db, item) else {
            continue;
        };
        let range = node.text_range();
        let name = match *item.kind(db) {
            ItemKind::Function | ItemKind::Value => {
                let Some(name) = item.name(db) else {
                    continue;
                };
                Some(name)
            }
            ItemKind::Statement => None,
        };
        // A registration call (`setGeneric("name", ...)`) is a named item without an assignment;
        // it selects the string name.
        if node.kind() == CALL_EXPR {
            if let Some(SymbolCall {
                kind,
                name: Some((name, selection)),
                detail,
                children,
            }) = classify_symbol_call(&node)
            {
                symbols.push(DocumentSymbol {
                    name,
                    kind,
                    detail,
                    range,
                    selection,
                    children,
                });
            }
            continue;
        }
        let Some(name) = name else {
            continue;
        };
        let selection = item_name_range(db, item).unwrap_or(range);
        // An assigned S4/R6 construction keeps the assigned name but takes the construct's kind,
        // detail, and members.
        let (kind, detail, children) =
            match child_node(&node, CALL_EXPR).and_then(|call| classify_symbol_call(&call)) {
                Some(construct) => (construct.kind, construct.detail, construct.children),
                None => {
                    let kind = if matches!(*item.kind(db), ItemKind::Function) {
                        DocumentSymbolKind::Function
                    } else {
                        DocumentSymbolKind::Value
                    };
                    let children = node
                        .descendants()
                        .find(|child| child.kind() == FUNCTION_DEF)
                        .map(|function| nested_functions(&function))
                        .unwrap_or_default();
                    (kind, function_detail(&node), children)
                }
            };
        symbols.push(DocumentSymbol {
            name: name.as_str().to_owned(),
            kind,
            detail,
            range,
            selection,
            children,
        });
    }
    let root = semantics::parse(db, file).syntax_node();
    for definition in root
        .children()
        .filter(|node| node.kind() == TYPE_DEFINITION)
    {
        let keyword = type_definition_keyword(&definition);
        let kind = if keyword == "alias" {
            DocumentSymbolKind::AliasDefinition
        } else {
            DocumentSymbolKind::TypeDefinition
        };
        let Some(name_token) =
            child_node(&definition, NAME).and_then(|name| child_token(&name, IDENT))
        else {
            continue;
        };
        symbols.push(DocumentSymbol {
            name: name_token.text().to_owned(),
            kind,
            detail: Some(keyword),
            range: definition.text_range(),
            selection: name_token.text_range(),
            children: definition_tags(&definition),
        });
    }
    for directive in root
        .descendants()
        .filter(|node| node.kind() == ANNOTATION_DIRECTIVE)
    {
        let (kind, detail) = match directive_name(&directive).as_deref() {
            Some("type") => (DocumentSymbolKind::TypeDefinition, "@type"),
            Some("opaque") => (DocumentSymbolKind::TypeDefinition, "@opaque"),
            Some("alias") => (DocumentSymbolKind::AliasDefinition, "@alias"),
            _ => continue,
        };
        let Some(name_token) =
            child_node(&directive, NAME).and_then(|name| child_token(&name, IDENT))
        else {
            continue;
        };
        symbols.push(DocumentSymbol::leaf(
            name_token.text().to_owned(),
            kind,
            Some(detail.to_owned()),
            directive.text_range(),
            name_token.text_range(),
        ));
    }
    let text = file.text(db);
    let lines = Lines::new(text);
    let mut scoped = Vec::new();
    for header in section_headers(&root, text, &lines) {
        // A bare `# ----` separator still ends the section above it, but a symbol needs a name.
        if header.title.is_empty() {
            continue;
        }
        let section = DocumentSymbol::leaf(
            header.title,
            DocumentSymbolKind::Section,
            None,
            TextRange::new(header.range.start(), lines.end_of(text, header.end_line)),
            header.range,
        );
        match header.scope {
            None => symbols.push(section),
            Some(_) => scoped.push(section),
        }
    }
    // A section inside a function body belongs to the innermost listed symbol around it. One in
    // a block the outline does not list, such as a `test_that` body, has nowhere to go.
    for section in scoped {
        insert_scoped_section(&mut symbols, section);
    }
    nest_sections(symbols, TextSize::of(text) + TextSize::from(1))
}

fn insert_scoped_section(symbols: &mut [DocumentSymbol], section: DocumentSymbol) {
    let Some(owner) = symbols.iter_mut().find(|symbol| {
        symbol.kind != DocumentSymbolKind::Section && symbol.range.contains_range(section.range)
    }) else {
        return;
    };
    let inner = owner.children.iter().any(|child| {
        child.kind != DocumentSymbolKind::Section && child.range.contains_range(section.range)
    });
    if inner {
        insert_scoped_section(&mut owner.children, section);
    } else {
        owner.children.push(section);
    }
}

/// Sections nest by containment: a section's range ends where the next header of the same or a
/// higher level in its scope begins, so every symbol it contains sorts after it and before that
/// header. Each symbol's own children nest the same way, which places the sections of a function
/// body under that function.
fn nest_sections(mut symbols: Vec<DocumentSymbol>, end: TextSize) -> Vec<DocumentSymbol> {
    symbols.sort_by_key(|symbol| (symbol.range.start(), Reverse(symbol.range.end())));
    let mut nested: Vec<DocumentSymbol> = Vec::new();
    let mut open: Vec<DocumentSymbol> = Vec::new();
    for mut symbol in symbols {
        close_sections(&mut open, &mut nested, symbol.range.start());
        if symbol.kind == DocumentSymbolKind::Section {
            open.push(symbol);
        } else {
            if !symbol.children.is_empty() {
                let children = mem::take(&mut symbol.children);
                symbol.children = nest_sections(children, symbol.range.end());
            }
            match open.last_mut() {
                Some(section) => section.children.push(symbol),
                None => nested.push(symbol),
            }
        }
    }
    close_sections(&mut open, &mut nested, end);
    nested
}

/// Closes every open section that ends before `start`, attaching it to its parent.
fn close_sections(
    open: &mut Vec<DocumentSymbol>,
    nested: &mut Vec<DocumentSymbol>,
    start: TextSize,
) {
    while open
        .last()
        .is_some_and(|section| section.range.end() < start)
    {
        let Some(section) = open.pop() else {
            break;
        };
        match open.last_mut() {
            Some(parent) => parent.children.push(section),
            None => nested.push(section),
        }
    }
}

/// Functions assigned by name inside `function`, each with its own nested functions. Anonymous
/// functions are searched through, because a helper defined inside an `lapply` callback is still
/// one a reader looks for.
fn nested_functions(function: &SyntaxNode) -> Vec<DocumentSymbol> {
    let mut found = Vec::new();
    let mut stack: Vec<SyntaxNode> = function.children().collect();
    stack.reverse();
    while let Some(node) = stack.pop() {
        if let Some(binary) = BinaryExpr::cast(node.clone())
            && binary
                .operator()
                .is_some_and(|operator| matches!(operator.kind(), LESS_MINUS | EQ | COLON_EQ))
            && let Some(name) = binary.lhs().filter(|lhs| lhs.kind() == NAME)
            && let Some(value) = binary.rhs().filter(|rhs| rhs.kind() == FUNCTION_DEF)
        {
            found.push(DocumentSymbol {
                name: display_name_text(name.text()),
                kind: DocumentSymbolKind::Function,
                detail: function_detail(&value),
                range: node.text_range(),
                selection: name.text_range(),
                children: nested_functions(&value),
            });
            continue;
        }
        let start = stack.len();
        stack.extend(node.children());
        stack[start..].reverse();
    }
    found
}

/// A backticked name is listed by its spelling, as R reads it.
fn display_name_text(text: &str) -> String {
    text.strip_prefix('`')
        .and_then(|rest| rest.strip_suffix('`'))
        .unwrap_or(text)
        .to_owned()
}

/// The ranges a selection grows through from `offset`, innermost first: the token, the text
/// inside a string's quotes, then each enclosing node, where a block, an argument list, a
/// parameter list, or parentheses first select their contents without the delimiters.
pub fn selection_ranges(db: &dyn Db, file: SourceFile, offset: TextSize) -> Vec<TextRange> {
    let root = semantics::parse(db, file).syntax_node();
    let text = file.text(db);
    let mut ranges: Vec<TextRange> = Vec::new();
    let mut push = |range: TextRange| {
        // An editor rejects the whole answer when a range leaves the cursor out, which the
        // contents of a block or a string do for a cursor on the delimiter or the indentation.
        if range.is_empty() || offset < range.start() || range.end() < offset {
            return;
        }
        // Each step must grow the previous one.
        if ranges
            .last()
            .is_none_or(|last| *last != range && range.contains_range(*last))
        {
            ranges.push(range);
        }
    };
    let token = match root.token_at_offset(offset) {
        TokenAtOffset::None => None,
        TokenAtOffset::Single(token) => Some(token),
        TokenAtOffset::Between(left, right) => {
            if right.kind().is_trivia() && !left.kind().is_trivia() {
                Some(left)
            } else {
                Some(right)
            }
        }
    };
    let mut parent = Some(root.clone());
    if let Some(token) = token {
        if !matches!(token.kind(), WHITESPACE | NEWLINE) {
            if matches!(token.kind(), STRING | RAW_STRING) {
                push(string_contents(&token));
            }
            push(token.text_range());
        }
        parent = token.parent();
    }
    for node in parent.iter().flat_map(|node| node.ancestors()) {
        if matches!(
            node.kind(),
            BRACE_EXPR | ARGUMENT_LIST | PARAMETER_LIST | PAREN_EXPR
        ) && let Some(contents) = delimited_contents(&node, text)
        {
            push(contents);
        }
        push(node.text_range());
    }
    ranges
}

/// The text between a string token's quotes; a raw string keeps its `r"(` and `)"` delimiters
/// out as well.
fn string_contents(token: &SyntaxToken) -> TextRange {
    let text = token.text();
    let range = token.text_range();
    let (open, close) = if token.kind() == RAW_STRING {
        let Some(open) = text.find(['(', '[', '{']) else {
            return range;
        };
        // The closing `)"` mirrors the opening `r"`, dashes included.
        (open + 1, open)
    } else {
        (1, 1)
    };
    match (
        TextSize::try_from(open),
        TextSize::try_from(text.len().saturating_sub(close)),
    ) {
        (Ok(start), Ok(end)) if start <= end => {
            TextRange::new(range.start() + start, range.start() + end)
        }
        _ => range,
    }
}

/// The node's text without its first and last token (the delimiters), trimmed of whitespace.
fn delimited_contents(node: &SyntaxNode, text: &str) -> Option<TextRange> {
    let first = node.first_token()?;
    let last = node.last_token()?;
    if first == last {
        return None;
    }
    let start = usize::from(first.text_range().end());
    let end = usize::from(last.text_range().start());
    let inside = text.get(start..end)?;
    let leading = inside.len() - inside.trim_start().len();
    let trimmed = inside.trim();
    let start = TextSize::try_from(start + leading).ok()?;
    Some(TextRange::at(start, TextSize::of(trimmed)))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldKind {
    /// Braces, parentheses, argument and parameter lists, and multi-line strings.
    Block,
    /// A run of comment lines.
    Comment,
    /// An RStudio-style section, from its header to the next header of the same or a higher
    /// level.
    Section,
    /// The lines between `# region` and `# endregion` markers.
    Region,
}

/// Zero-based, inclusive lines. Lines are counted the same in every position encoding, so the
/// server sends them unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fold {
    pub start_line: u32,
    pub end_line: u32,
    pub kind: FoldKind,
}

/// A block keeps its closing delimiter's line visible, as rust-analyzer does, so a folded
/// function still shows where it ends.
pub fn folding_ranges(db: &dyn Db, file: SourceFile) -> Vec<Fold> {
    let root = semantics::parse(db, file).syntax_node();
    let text = file.text(db);
    let lines = Lines::new(text);
    let mut folds = Vec::new();
    let mut push = |start_line: u32, end_line: u32, kind: FoldKind| {
        if end_line > start_line {
            folds.push(Fold {
                start_line,
                end_line,
                kind,
            });
        }
    };
    for element in root.descendants_with_tokens() {
        let (range, is_block) = match &element {
            SyntaxElement::Node(node) => (
                node.text_range(),
                matches!(
                    node.kind(),
                    BRACE_EXPR | PAREN_EXPR | ARGUMENT_LIST | PARAMETER_LIST
                ),
            ),
            SyntaxElement::Token(token) => (
                token.text_range(),
                matches!(token.kind(), STRING | RAW_STRING),
            ),
        };
        if is_block {
            let start = lines.line_of(range.start());
            let end = lines.line_of(range.end());
            push(start, end.saturating_sub(1), FoldKind::Block);
        }
    }

    let headers = section_headers(&root, text, &lines);
    for header in &headers {
        push(header.line, header.end_line, FoldKind::Section);
    }
    let mut region_starts: Vec<u32> = Vec::new();
    let mut comment_lines: Vec<u32> = Vec::new();
    for token in root
        .descendants_with_tokens()
        .filter_map(SyntaxElement::into_token)
        .filter(|token| token.kind() == COMMENT)
    {
        let start = token.text_range().start();
        // A trailing comment belongs to its code line, not to a comment block.
        if !lines.text_before(text, start).trim().is_empty() {
            continue;
        }
        let line = lines.line_of(start);
        let marker = token
            .text()
            .trim_start_matches('#')
            .split_whitespace()
            .next();
        if marker == Some("endregion") {
            if let Some(start) = region_starts.pop() {
                push(start, line, FoldKind::Region);
            }
        } else if marker == Some("region") {
            region_starts.push(line);
        } else if !headers.iter().any(|header| header.line == line) {
            comment_lines.push(line);
        }
    }
    comment_lines.dedup();
    let mut run: Option<(u32, u32)> = None;
    for line in comment_lines {
        run = match run {
            Some((start, end)) if line == end + 1 => Some((start, line)),
            Some((start, end)) => {
                push(start, end, FoldKind::Comment);
                Some((line, line))
            }
            None => Some((line, line)),
        };
    }
    if let Some((start, end)) = run {
        push(start, end, FoldKind::Comment);
    }
    folds.sort_by_key(|fold| (fold.start_line, Reverse(fold.end_line)));
    folds.dedup_by_key(|fold| (fold.start_line, fold.end_line));
    folds
}

/// An RStudio section header: a comment alone on its line whose text ends in four or more `-`,
/// `=`, or `#` characters. Its level is the number of leading `#` characters.
struct SectionHeader {
    title: String,
    level: usize,
    range: TextRange,
    line: u32,
    /// The last non-blank line before the next header of the same or a higher level in the same
    /// scope, or before the scope ends.
    end_line: u32,
    /// The enclosing block or argument list, or `None` at the top level of the file.
    scope: Option<TextRange>,
}

fn section_headers(root: &SyntaxNode, text: &str, lines: &Lines) -> Vec<SectionHeader> {
    let mut headers: Vec<SectionHeader> = Vec::new();
    for token in root
        .descendants_with_tokens()
        .filter_map(SyntaxElement::into_token)
        .filter(|token| token.kind() == COMMENT)
    {
        let comment = token.text().trim_end();
        let body = comment.trim_start_matches('#');
        let level = comment.len() - body.len();
        let title = body.trim_end_matches(['-', '=', '#']);
        if body.len() - title.len() < 4 || body.starts_with(['\'', ':']) {
            continue;
        }
        let range = token.text_range();
        let line = lines.line_of(range.start());
        if !lines.text_before(text, range.start()).trim().is_empty() {
            continue;
        }
        let scope = token
            .parent_ancestors()
            .find(|node| matches!(node.kind(), BRACE_EXPR | ARGUMENT_LIST))
            .map(|block| block.text_range());
        headers.push(SectionHeader {
            title: title.trim().to_owned(),
            level,
            range,
            line,
            end_line: line,
            scope,
        });
    }
    let last_content_line = |scope: Option<TextRange>| match scope {
        // The closing delimiter's line stays visible.
        Some(block) => lines.line_of(block.end()).saturating_sub(1),
        None => lines.line_of(TextSize::of(text.trim_end())),
    };
    for index in 0..headers.len() {
        let (line, level, scope) = (
            headers[index].line,
            headers[index].level,
            headers[index].scope,
        );
        let mut end = headers[index + 1..]
            .iter()
            .find(|next| next.scope == scope && next.level <= level)
            .map_or_else(
                || last_content_line(scope),
                |next| next.line.saturating_sub(1),
            );
        while end > line && lines.is_blank(text, end) {
            end -= 1;
        }
        headers[index].end_line = end;
    }
    headers
}

/// Line starts of a text, for mapping offsets to zero-based lines.
struct Lines {
    starts: Vec<TextSize>,
}

impl Lines {
    fn new(text: &str) -> Self {
        let starts = once(TextSize::from(0))
            .chain(
                text.match_indices('\n')
                    .filter_map(|(at, _)| TextSize::try_from(at + 1).ok()),
            )
            .collect();
        Lines { starts }
    }

    fn line_of(&self, offset: TextSize) -> u32 {
        let line = self
            .starts
            .partition_point(|start| *start <= offset)
            .saturating_sub(1);
        u32::try_from(line).unwrap_or(u32::MAX)
    }

    /// The offset of the line's end, before its newline.
    fn end_of(&self, text: &str, line: u32) -> TextSize {
        let next = usize::try_from(line).map_or(usize::MAX, |line| line.saturating_add(1));
        self.starts
            .get(next)
            .map_or(TextSize::of(text), |start| *start - TextSize::from(1))
    }

    fn text_before<'text>(&self, text: &'text str, offset: TextSize) -> &'text str {
        let line = usize::try_from(self.line_of(offset)).unwrap_or_default();
        let start = self.starts.get(line).copied().unwrap_or_default();
        text.get(usize::from(start)..usize::from(offset))
            .unwrap_or_default()
    }

    fn is_blank(&self, text: &str, line: u32) -> bool {
        let index = usize::try_from(line).unwrap_or(usize::MAX);
        let Some(start) = self.starts.get(index) else {
            return true;
        };
        let end = self
            .starts
            .get(index + 1)
            .map_or(text.len(), |next| usize::from(*next));
        text.get(usize::from(*start)..end)
            .is_none_or(|line| line.trim().is_empty())
    }
}

/// `name` is used only for bare statements; assigned constructions keep the assigned name.
struct SymbolCall {
    kind: DocumentSymbolKind,
    name: Option<(String, TextRange)>,
    detail: Option<String>,
    children: Vec<DocumentSymbol>,
}

const R6_CLASS_FORMALS: &[&str] = &[
    "classname",
    "public",
    "private",
    "active",
    "inherit",
    "lock_objects",
    "class",
    "portable",
    "lock_class",
    "cloneable",
    "parent_env",
    "lock",
];

const TEST_THAT_FORMALS: &[&str] = &["desc", "code"];

fn matched_call_argument<'a>(
    arguments: &'a [semantics::metadata::CallArgument],
    formals: &[&str],
    name: &str,
) -> Option<&'a SyntaxNode> {
    let matched = semantics::match_r_arguments(
        formals,
        arguments.iter().map(|argument| argument.name.as_deref()),
        semantics::MatchMode::Partial,
    );
    matched
        .formal_at(formals, name, arguments)
        .and_then(|argument| argument.value.as_ref())
}

fn classify_symbol_call(call: &SyntaxNode) -> Option<SymbolCall> {
    let call = semantics::metadata::call_parts(call)?;
    let (kind, formals, name_parameter, detail, children) = match call.callee.as_str() {
        "setClass" => (
            DocumentSymbolKind::S4Class,
            semantics::s4::SET_CLASS_FORMALS,
            "Class",
            None,
            s4_slots(&call.arguments),
        ),
        "setGeneric" => (
            DocumentSymbolKind::S4Generic,
            semantics::s4::SET_GENERIC_FORMALS,
            "name",
            None,
            Vec::new(),
        ),
        "setMethod" => {
            let classes: Vec<String> = matched_call_argument(
                &call.arguments,
                semantics::s4::SET_METHOD_FORMALS,
                "signature",
            )
            .into_iter()
            .flat_map(s4_signature_strings)
            .filter_map(|class| semantics::s4::string_literal(&class))
            .map(|(name, _)| name)
            .collect();
            let signature = if classes.is_empty() {
                "Unknown".to_owned()
            } else {
                classes.join(", ")
            };
            (
                DocumentSymbolKind::S4Method,
                semantics::s4::SET_METHOD_FORMALS,
                "f",
                Some(signature),
                Vec::new(),
            )
        }
        "R6Class" => (
            DocumentSymbolKind::R6Class,
            R6_CLASS_FORMALS,
            "classname",
            None,
            r6_members(&call.arguments),
        ),
        _ => return None,
    };
    Some(SymbolCall {
        kind,
        name: matched_call_argument(&call.arguments, formals, name_parameter)
            .and_then(semantics::s4::string_literal),
        detail,
        children,
    })
}

/// The named slots of `setClass`'s `representation(...)` or `slots = c(...)`. An unnamed
/// `representation` argument is a superclass, not a slot.
fn s4_slots(arguments: &[semantics::metadata::CallArgument]) -> Vec<DocumentSymbol> {
    let matched = semantics::match_r_arguments(
        semantics::s4::SET_CLASS_FORMALS,
        arguments.iter().map(|argument| argument.name.as_deref()),
        semantics::MatchMode::Partial,
    );
    let is_named = |argument: &SyntaxNode| {
        argument
            .children_with_tokens()
            .any(|element| element.kind() == EQ)
    };
    let representation = matched
        .formal_at(
            semantics::s4::SET_CLASS_FORMALS,
            "representation",
            arguments,
        )
        .and_then(|argument| argument.value.as_ref())
        .filter(|call| {
            semantics::metadata::call_parts(call)
                .is_some_and(|parts| parts.callee == "representation")
        });
    let slots = matched
        .formal_at(semantics::s4::SET_CLASS_FORMALS, "slots", arguments)
        .and_then(|argument| argument.value.as_ref())
        .filter(|call| call.kind() == CALL_EXPR);
    representation
        .into_iter()
        .chain(slots)
        .filter_map(|call| child_node(call, ARGUMENT_LIST))
        .flat_map(|list| list.children().filter(|child| child.kind() == ARGUMENT))
        .filter(|slot| is_named(slot))
        .filter_map(|slot| {
            let name = child_node(&slot, NAME)?;
            Some(DocumentSymbol::leaf(
                name.text().to_string(),
                DocumentSymbolKind::S4Slot,
                slot.children()
                    .find(|child| child.kind() != NAME)
                    .and_then(|value| semantics::s4::string_literal(&value))
                    .map(|(class, _)| class),
                slot.text_range(),
                name.text_range(),
            ))
        })
        .collect()
}

fn r6_members(arguments: &[semantics::metadata::CallArgument]) -> Vec<DocumentSymbol> {
    let matched = semantics::match_r_arguments(
        R6_CLASS_FORMALS,
        arguments.iter().map(|argument| argument.name.as_deref()),
        semantics::MatchMode::Partial,
    );
    let mut members = Vec::new();
    for field in ["public", "private", "active"] {
        let Some(list_arguments) = matched
            .formal_at(R6_CLASS_FORMALS, field, arguments)
            .and_then(|argument| argument.value.as_ref())
            .filter(|list| list.kind() == CALL_EXPR)
            .and_then(|list| child_node(list, ARGUMENT_LIST))
        else {
            continue;
        };
        for member in list_arguments
            .children()
            .filter(|child| child.kind() == ARGUMENT)
        {
            let Some(name) = child_node(&member, NAME) else {
                continue;
            };
            let value = member.children().find(|child| child.kind() != NAME);
            let is_function = value
                .as_ref()
                .is_some_and(|value| value.kind() == FUNCTION_DEF);
            let kind = if is_function && field != "active" {
                DocumentSymbolKind::R6Method
            } else {
                DocumentSymbolKind::R6Field
            };
            let detail = value
                .as_ref()
                .filter(|_| is_function)
                .and_then(function_detail);
            members.push(DocumentSymbol::leaf(
                name.text().to_string(),
                kind,
                detail,
                member.text_range(),
                name.text_range(),
            ));
        }
    }
    members
}

/// The tags of a definition whose body is a tag or a union of tags.
fn definition_tags(definition: &SyntaxNode) -> Vec<DocumentSymbol> {
    let body = definition
        .children()
        .find(|child| matches!(child.kind(), TYPE_UNION | TYPE_TAG));
    let tags: Vec<SyntaxNode> = match body {
        Some(union) if union.kind() == TYPE_UNION => union
            .children()
            .filter(|child| child.kind() == TYPE_TAG)
            .collect(),
        Some(tag) => vec![tag],
        None => Vec::new(),
    };
    tags.into_iter()
        .filter_map(|tag| {
            let name = child_node(&tag, NAME)?;
            Some(DocumentSymbol::leaf(
                name.text().to_string(),
                DocumentSymbolKind::Tag,
                None,
                tag.text_range(),
                name.text_range(),
            ))
        })
        .collect()
}

fn function_detail(node: &SyntaxNode) -> Option<String> {
    let function = node
        .descendants()
        .find(|child| child.kind() == FUNCTION_DEF)?;
    let parameters = child_node(&function, PARAMETER_LIST)?;
    let names: Vec<String> = parameters
        .children()
        .filter(|child| child.kind() == PARAMETER)
        .filter_map(|parameter| {
            parameter
                .children_with_tokens()
                .filter_map(SyntaxElement::into_token)
                .find(|token| matches!(token.kind(), IDENT | DOTS))
                .map(|token| token.text().to_owned())
        })
        .collect();
    Some(format!("fn({})", names.join(", ")))
}

/// An action an editor shows above a line. A reference count is only a place here: counting
/// searches the project, so the server resolves it when the editor shows the lens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeLens {
    pub kind: CodeLensKind,
    pub range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeLensKind {
    RunFile,
    Test { name: String },
    References,
}

/// "Run file" sits on the first top-level statement, so a file of definitions alone (a package's
/// `R/` file, say) has nothing to run and no lens. A test is a top-level `test_that` call whose
/// description is a plain string, which is what an editor can pass on to select it.
pub fn code_lenses(db: &dyn Db, file: SourceFile) -> Vec<CodeLens> {
    let mut lenses = Vec::new();
    let mut run_file = false;
    for &item in item_tree(db, file) {
        match *item.kind(db) {
            ItemKind::Function => {
                if let Some(range) = item_name_range(db, item) {
                    lenses.push(CodeLens {
                        kind: CodeLensKind::References,
                        range,
                    });
                }
            }
            ItemKind::Value => {}
            ItemKind::Statement => {
                let Some(node) = item_node(db, item) else {
                    continue;
                };
                if !run_file {
                    run_file = true;
                    lenses.push(CodeLens {
                        kind: CodeLensKind::RunFile,
                        range: node.text_range(),
                    });
                }
                if let Some(call) = semantics::metadata::call_parts(&node)
                    && call.callee == "test_that"
                    && let Some((name, _)) =
                        matched_call_argument(&call.arguments, TEST_THAT_FORMALS, "desc")
                            .and_then(semantics::s4::string_literal)
                            .filter(|(name, _)| !name.contains('\\'))
                {
                    lenses.push(CodeLens {
                        kind: CodeLensKind::Test { name },
                        range: node.text_range(),
                    });
                }
            }
        }
    }
    lenses
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceSymbol {
    pub name: String,
    pub kind: DocumentSymbolKind,
    pub target: NavigationTarget,
}

pub fn workspace_symbols(db: &dyn Db, files: ProjectFiles, query: &str) -> Vec<WorkspaceSymbol> {
    // A non-syntactic name is listed by its plain spelling, so a backquoted query still finds it.
    let query = query.trim_matches('`');
    let mut symbols: Vec<(MatchScore, WorkspaceSymbol)> = Vec::new();
    for &file in files.files(db) {
        symbols.extend(searchable_symbols(db, file).iter().filter_map(|symbol| {
            Some((
                search_match(&symbol.name, query)?,
                WorkspaceSymbol {
                    name: symbol.name.clone(),
                    kind: symbol.kind,
                    target: NavigationTarget {
                        file,
                        range: symbol.selection,
                    },
                },
            ))
        }));
    }
    symbols.sort_by_cached_key(|(score, symbol)| {
        (*score, symbol.name.to_lowercase(), symbol.name.clone())
    });
    symbols.truncate(COMPLETION_LIMIT);
    symbols.into_iter().map(|(_, symbol)| symbol).collect()
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct SearchableSymbol {
    name: String,
    kind: DocumentSymbolKind,
    selection: TextRange,
}

/// A file's outline entries and their direct children, flattened. Memoized because a workspace
/// search reads every file on each keystroke in the search box, and rebuilding every outline took
/// about half a second at 300,000 lines.
#[salsa::tracked(returns(ref))]
fn searchable_symbols(db: &dyn Db, file: SourceFile) -> Vec<SearchableSymbol> {
    let mut symbols = Vec::new();
    for symbol in document_symbols(db, file) {
        for entry in once(&symbol).chain(&symbol.children) {
            symbols.push(SearchableSymbol {
                name: entry.name.clone(),
                kind: entry.kind,
                selection: entry.selection,
            });
        }
    }
    symbols
}

struct AnnotationTypeCursor {
    name: String,
    range: TextRange,
    /// Binder names, binder declarations, and `fn` hover as themselves but navigate nowhere.
    navigable: bool,
}

fn annotation_type_at(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
) -> Option<AnnotationTypeCursor> {
    let annotation = annotation_at(&semantics::parse(db, file).syntax_node(), offset)?;
    let token = annotation
        .descendants_with_tokens()
        .filter_map(SyntaxElement::into_token)
        .find(|token| {
            matches!(token.kind(), IDENT | NULL_KW) && token.text_range().contains_inclusive(offset)
        })?;
    let parent = token.parent()?;
    let resolvable = match parent.kind() {
        TYPE_REF => token.kind() == IDENT,
        NAME => {
            let grandparent = parent.parent()?;
            match grandparent.kind() {
                TYPE_APPLY | TYPE_DEFINITION => true,
                ANNOTATION_DIRECTIVE if is_type_directive(&grandparent) => true,
                other if type_kind(other) => false,
                _ => return None,
            }
        }
        other if type_kind(other) => false,
        _ => return None,
    };
    let name = token.text().to_owned();
    let navigable = resolvable && !binder_names(&annotation).contains(&name);
    Some(AnnotationTypeCursor {
        name,
        range: token.text_range(),
        navigable,
    })
}

// S4 names are string literals inside `setClass`/`setGeneric`/`setMethod`/`new` calls, invisible
// to naming analysis, so they are recovered structurally.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum S4Kind {
    Class,
    Generic,
}

struct S4Occurrence {
    name: String,
    kind: S4Kind,
    /// The content range inside the quotes, absolute.
    range: TextRange,
    is_declaration: bool,
}

fn s4_occurrences_in(db: &dyn Db, file: SourceFile) -> Vec<S4Occurrence> {
    use semantics::s4;
    let root = semantics::parse(db, file).syntax_node();
    let mut occurrences = Vec::new();
    let mut push = |node: Option<&SyntaxNode>, kind: S4Kind, is_declaration: bool| {
        if let Some((name, range)) = node.and_then(s4::string_literal) {
            occurrences.push(S4Occurrence {
                name,
                kind,
                range,
                is_declaration,
            });
        }
    };
    for node in root.descendants().filter(|node| node.kind() == CALL_EXPR) {
        let Some(call) = semantics::metadata::call_parts(&node) else {
            continue;
        };
        let arg = |formals, name| matched_call_argument(&call.arguments, formals, name);
        match call.callee.as_str() {
            "setClass" => push(arg(s4::SET_CLASS_FORMALS, "Class"), S4Kind::Class, true),
            "setGeneric" => push(arg(s4::SET_GENERIC_FORMALS, "name"), S4Kind::Generic, true),
            // The generic's body dispatches by name, so a rename must cover it.
            "standardGeneric" => push(
                arg(s4::STANDARD_GENERIC_FORMALS, "f"),
                S4Kind::Generic,
                false,
            ),
            "setMethod" => {
                let matched = semantics::match_r_arguments(
                    s4::SET_METHOD_FORMALS,
                    call.arguments.iter().map(|a| a.name.as_deref()),
                    semantics::MatchMode::Partial,
                );
                let get = |name| {
                    matched
                        .formal_at(s4::SET_METHOD_FORMALS, name, &call.arguments)
                        .and_then(|a| a.value.as_ref())
                };
                push(get("f"), S4Kind::Generic, false);
                for class in get("signature").into_iter().flat_map(s4_signature_strings) {
                    push(Some(&class), S4Kind::Class, false);
                }
            }
            "new" => push(arg(s4::NEW_FORMALS, "Class"), S4Kind::Class, false),
            _ => {}
        }
    }
    occurrences
}

fn s4_signature_strings(signature: &SyntaxNode) -> Vec<SyntaxNode> {
    if is_string_literal(signature) {
        return vec![signature.clone()];
    }
    semantics::metadata::call_parts(signature)
        .map(|call| {
            call.arguments
                .into_iter()
                .filter_map(|argument| argument.value)
                .filter(is_string_literal)
                .collect()
        })
        .unwrap_or_default()
}

fn is_string_literal(node: &SyntaxNode) -> bool {
    node.kind() == LITERAL
        && node
            .children_with_tokens()
            .any(|element| element.kind() == STRING)
}

fn type_kind(kind: SyntaxKind) -> bool {
    matches!(
        kind,
        TYPE_REF
            | TYPE_APPLY
            | TYPE_VECTOR
            | TYPE_UNION
            | TYPE_FUNCTION
            | TYPE_RECORD
            | TYPE_TUPLE
            | TYPE_LIST
            | TYPE_PAREN
            | TYPE_BINDER_LIST
            | TYPE_BINDER
            | TYPE_PARAMETER_LIST
            | TYPE_ARG_LIST
    )
}

fn directive_name(directive: &SyntaxNode) -> Option<String> {
    let mut name = String::new();
    let mut end: Option<TextSize> = None;
    for element in directive.children_with_tokens() {
        let Some(token) = element.as_token() else {
            break;
        };
        match token.kind() {
            AT => {
                end = Some(token.text_range().end());
            }
            WHITESPACE | NEWLINE => break,
            // Only touching tokens join: `@if-unknown` lexes as `if` `-` `unknown`.
            _ if end.is_some() && Some(token.text_range().start()) == end => {
                name.push_str(token.text());
                end = Some(token.text_range().end());
            }
            _ => break,
        }
    }
    (!name.is_empty()).then_some(name)
}

fn is_type_directive(directive: &SyntaxNode) -> bool {
    directive_name(directive).is_some_and(|name| is_definition_keyword(&name))
}

/// The type parameters a region's types may name: a `#:` block's or a type definition's
/// own binders, or the `<...>` of the function an inline parameter or return type belongs to.
fn binder_names(region: &SyntaxNode) -> Vec<String> {
    let Some(scope) = binder_scope(region) else {
        return Vec::new();
    };
    let binders = if matches!(scope.kind(), ANNOTATION | TYPE_DEFINITION) {
        Some(scope)
    } else {
        child_node(&scope, TYPE_BINDER_LIST)
    };
    let Some(binders) = binders else {
        return Vec::new();
    };
    binders
        .descendants()
        .filter(|node| node.kind() == TYPE_BINDER)
        .filter_map(|binder| {
            binder
                .descendants_with_tokens()
                .filter_map(SyntaxElement::into_token)
                .find(|token| token.kind() == IDENT)
                .map(|token| token.text().to_string())
        })
        .collect()
}

/// The node whose `<...>` binders a region's types see: the region itself for a `#:` block or
/// a type definition, otherwise the function an inline parameter or return type belongs to.
fn binder_scope(region: &SyntaxNode) -> Option<SyntaxNode> {
    if matches!(region.kind(), ANNOTATION | TYPE_DEFINITION) {
        return Some(region.clone());
    }
    // A binding's type and the type of `@Name(value)` see no enclosing function's binders, as
    // in the checker.
    if region.kind() == NEW_TYPE
        || region
            .parent()
            .is_some_and(|parent| parent.kind() == BINARY_EXPR)
    {
        return None;
    }
    region.ancestors().find(|node| node.kind() == FUNCTION_DEF)
}

struct TypeParameterCursor {
    name: String,
    range: TextRange,
    scope: SyntaxNode,
}

/// A `<T>` binder, or a type that names one in scope.
fn type_parameter_at(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
) -> Option<TypeParameterCursor> {
    let root = semantics::parse(db, file).syntax_node();
    let region = annotation_at(&root, offset)?;
    let token = region
        .descendants_with_tokens()
        .filter_map(SyntaxElement::into_token)
        .find(|token| token.kind() == IDENT && token.text_range().contains_inclusive(offset))?;
    if !is_type_parameter_token(&token) {
        return None;
    }
    let name = token.text().to_owned();
    if !binder_names(&region).contains(&name) {
        return None;
    }
    Some(TypeParameterCursor {
        name,
        range: token.text_range(),
        scope: binder_scope(&region)?,
    })
}

fn is_type_parameter_token(token: &SyntaxToken) -> bool {
    let Some(parent) = token.parent() else {
        return false;
    };
    parent.kind() == TYPE_REF
        || (parent.kind() == NAME
            && parent
                .parent()
                .is_some_and(|grandparent| grandparent.kind() == TYPE_BINDER))
}

fn type_parameter_occurrences(file: SourceFile, cursor: &TypeParameterCursor) -> Vec<Occurrence> {
    let mut result = Vec::new();
    for region in cursor.scope.descendants().filter(is_type_region) {
        if binder_scope(&region).as_ref() != Some(&cursor.scope) {
            continue;
        }
        result.extend(
            region
                .descendants_with_tokens()
                .filter_map(SyntaxElement::into_token)
                .filter(|token| {
                    token.kind() == IDENT
                        && token.text() == cursor.name
                        && is_type_parameter_token(token)
                })
                .map(|token| Occurrence {
                    file,
                    range: token.text_range(),
                    is_declaration: token.parent().is_some_and(|parent| parent.kind() == NAME),
                }),
        );
    }
    result.sort_by_key(|occurrence| occurrence.range.start());
    result.dedup_by_key(|occurrence| occurrence.range);
    result
}

/// A tag's name: `:Some` in a value, a pattern, or a type. Tags are structural, so every tag of
/// the same name in the project is one symbol.
fn tag_at(db: &dyn Db, file: SourceFile, offset: TextSize) -> Option<(String, TextRange)> {
    let root = semantics::parse(db, file).syntax_node();
    let token = root.token_at_offset(offset).find_map(|token| {
        let node = tag_node_of(&token)?;
        let name = child_node(&node, NAME)?;
        Some(name.text().to_string()).zip(Some(name.text_range()))
    })?;
    Some(token)
}

fn tag_occurrences(db: &dyn Db, files: ProjectFiles, name: &str) -> Vec<Occurrence> {
    let mut result = Vec::new();
    for &file in files.files(db) {
        let tags = &spelled_names(db, file).tags;
        if tags.binary_search_by(|tag| tag.as_str().cmp(name)).is_err() {
            continue;
        }
        let root = semantics::parse(db, file).syntax_node();
        for node in root.descendants().filter(|node| is_tag_node(node.kind())) {
            let Some(tag_name) = child_node(&node, NAME) else {
                continue;
            };
            if tag_name.text() != name {
                continue;
            }
            // Listing a tag in a named type definition is the closest thing a structural tag has
            // to a declaration.
            let is_declaration = node.kind() == TYPE_TAG
                && node.ancestors().any(|ancestor| {
                    ancestor.kind() == TYPE_DEFINITION
                        || (ancestor.kind() == ANNOTATION_DIRECTIVE && is_type_directive(&ancestor))
                });
            result.push(Occurrence {
                file,
                range: tag_name.text_range(),
                is_declaration,
            });
        }
    }
    result
}

/// Where the stubs list a tag in a `@type` or `@alias` declaration, such as `:Ok` in the
/// standard library's `Result`.
fn stub_tag_target(db: &dyn Db, name: &str) -> Option<StubTarget> {
    let sources = StubSources::try_get(db)?;
    sources
        .sources(db)
        .iter()
        .enumerate()
        .find_map(|(source_index, (_, text))| {
            let mut line_start = 0;
            for line in text.split_inclusive('\n') {
                let trimmed = line.trim_start();
                if (trimmed.starts_with("@alias") || trimmed.starts_with("@type"))
                    && let Some(at) = tag_spelling(line, name)
                {
                    let start = TextSize::from((line_start + at) as u32);
                    return Some(StubTarget {
                        source_index,
                        range: TextRange::at(start, TextSize::from(name.len() as u32)),
                    });
                }
                line_start += line.len();
            }
            None
        })
        .or_else(|| {
            sources
                .sources(db)
                .iter()
                .enumerate()
                .find_map(|(source_index, (_, text))| {
                    let at = tag_spelling(text, name)?;
                    Some(StubTarget {
                        source_index,
                        range: TextRange::at(
                            TextSize::from(at as u32),
                            TextSize::from(name.len() as u32),
                        ),
                    })
                })
        })
}

/// Whether any stub mentions the tag, which fixes its name: renaming it in the project would
/// break every call into the library that produces or expects it.
fn stub_mentions_tag(db: &dyn Db, name: &str) -> bool {
    StubSources::try_get(db).is_some_and(|sources| {
        sources
            .sources(db)
            .iter()
            .any(|(_, text)| tag_spelling(text, name).is_some())
    })
}

/// The offset of `name` in a `:name` spelling inside `text`, matched as a whole word.
fn tag_spelling(text: &str, name: &str) -> Option<usize> {
    let needle = format!(":{name}");
    let mut from = 0;
    while let Some(found) = text.get(from..)?.find(&needle) {
        let at = from + found;
        let end = at + needle.len();
        let continues = text[end..]
            .chars()
            .next()
            .is_some_and(|next| next.is_alphanumeric() || next == '_' || next == '.');
        let preceded = text[..at].ends_with(':');
        if !continues && !preceded {
            return Some(at + 1);
        }
        from = end;
    }
    None
}

/// The type region holding `offset`: a `#:` block, or an inline annotation.
fn annotation_at(root: &SyntaxNode, offset: TextSize) -> Option<SyntaxNode> {
    root.descendants()
        .find(|node| is_type_region(node) && node.text_range().contains_inclusive(offset))
}

fn is_type_region(node: &SyntaxNode) -> bool {
    node.kind() == ANNOTATION || is_inline_annotation(node)
}

enum InlineTypeStart {
    Annotation,
    /// `count: word` at the start of a statement, which is R's `:` operator until a type and an
    /// assignment follow, so the word may be a type or a value.
    Operand,
}

/// How a type is being typed inline at `offset`, if one is: right after a parameter's or a
/// binding's `:`, or a function's `->`, before any type exists to form a region.
fn inline_type_start(root: &SyntaxNode, offset: TextSize) -> Option<InlineTypeStart> {
    let mut token = root.token_at_offset(offset).left_biased()?;
    // Step back over the word being typed and the spacing before it.
    let word = token.kind() == IDENT;
    if word {
        token = token.prev_token()?;
    }
    let spaced = token.kind() == WHITESPACE;
    if spaced {
        token = token.prev_token()?;
    }
    if let Some(region) = token.parent_ancestors().find(is_inline_annotation) {
        // A word after a function's complete return type starts the body.
        let starts_body = word
            && spaced
            && region.kind() == RETURN_TYPE
            && !matches!(
                token.kind(),
                MINUS_GREATER | PIPE | COMMA | COLON | EQ | LESS | L_PAREN | L_BRACKET | L_BRACE
            );
        return (!starts_body).then_some(InlineTypeStart::Annotation);
    }
    let operand = token.kind() == COLON
        && token.parent().is_some_and(|parent| {
            parent.kind() == BINARY_EXPR
                && parent.first_child().is_some_and(|lhs| lhs.kind() == NAME)
                && parent
                    .parent()
                    .is_some_and(|statement| matches!(statement.kind(), SOURCE_FILE | BRACE_EXPR))
        });
    operand.then_some(InlineTypeStart::Operand)
}

fn child_node(node: &SyntaxNode, kind: SyntaxKind) -> Option<SyntaxNode> {
    node.children().find(|child| child.kind() == kind)
}

fn child_token(node: &SyntaxNode, kind: SyntaxKind) -> Option<SyntaxToken> {
    node.children_with_tokens()
        .filter_map(SyntaxElement::into_token)
        .find(|token| token.kind() == kind)
}

fn annotation_type_hover(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    cursor: &AnnotationTypeCursor,
) -> Hover {
    // The file's own declaration, else the package's, as in the checker.
    let declared = if cursor.navigable {
        file_type_definitions(db, file)
            .iter()
            .chain(project_type_definitions(db, files).values())
            .find(|definition| definition.name.text(db) == cursor.name)
            .cloned()
    } else {
        None
    };
    // A project definition shadows the library's, as in the checker.
    let library_definition = || {
        let library = stubs(db)?;
        library
            .type_definitions
            .values()
            .find(|definition| definition.name.text(db) == cursor.name)
            .cloned()
    };
    let line = match declared
        .clone()
        .or_else(|| cursor.navigable.then(library_definition).flatten())
    {
        Some(definition) => {
            // The renderer names the parameters in order, so the body must be rendered through
            // the same renderer for its references to agree with the `<...>` list.
            let mut renderer = TypeRenderer::default();
            let binders: Vec<Binder<'_>> = definition
                .parameters
                .iter()
                .map(|parameter| Binder::constrained(*parameter, Constraint::Unconstrained))
                .collect();
            let parameters = renderer
                .render_binder_prefix(db, &binders)
                .unwrap_or_default();
            let body = renderer.render(db, definition.body);
            let keyword = definition_keyword(&definition);
            if definition.inline {
                format!("{keyword} {}{parameters} = {body}", cursor.name)
            } else {
                format!("@{keyword} {}{parameters} {{{body}}}", cursor.name)
            }
        }
        None => cursor.name.clone(),
    };
    // A definition with a mistake in it types nothing, and yet is where the name leads.
    let definition = if declared.is_none()
        && cursor.navigable
        && stubs(db).is_some_and(|library| library.nominals.contains(&cursor.name))
        && let Some(DefinitionTarget::Stub(declaration)) =
            type_name_definition(db, files, &cursor.name)
        && let Some(namespace) = declaring_namespace(db, &cursor.name)
    {
        Some(HoverDefinition::Stub {
            namespace: namespace.to_owned(),
            overloads: 0,
            declaration: Some(declaration),
            documentation: None,
        })
    } else {
        None
    };
    Hover {
        range: cursor.range,
        lines: vec![line],
        definition,
    }
}

/// The hover range spans only the declaration's own lines: a stitched block may hold several.
fn annotation_definition_hover(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<Hover> {
    let annotation = annotation_at(&semantics::parse(db, file).syntax_node(), offset)?;
    annotation
        .descendants()
        .filter(|node| node.kind() == ANNOTATION_DIRECTIVE && is_type_directive(node))
        .find_map(|directive| {
            let start = annotation
                .descendants_with_tokens()
                .filter_map(SyntaxElement::into_token)
                .filter(|token| {
                    token.kind() == ANNOTATION_MARKER
                        && token.text_range().start() <= directive.text_range().start()
                })
                .map(|token| token.text_range().start())
                .last()
                .unwrap_or_else(|| directive.text_range().start());
            let range = TextRange::new(start, directive.text_range().end());
            if !range.contains_inclusive(offset) {
                return None;
            }
            let name = child_node(&directive, NAME)?.text().to_string();
            let hover = annotation_type_hover(
                db,
                files,
                file,
                &AnnotationTypeCursor {
                    name,
                    range,
                    navigable: true,
                },
            );
            // The cursor is on the declaration, not on a name that leads to one.
            Some(Hover {
                definition: None,
                ..hover
            })
        })
}

fn type_name_occurrences(db: &dyn Db, files: ProjectFiles, name: &str) -> Vec<Occurrence> {
    let mut result = Vec::new();
    let unquoted = name.trim_matches('`');
    for &file in files.files(db) {
        let uses = &spelled_names(db, file).uses;
        if uses
            .binary_search_by(|(spelled, _)| spelled.as_str().cmp(unquoted))
            .is_err()
        {
            continue;
        }
        let root = semantics::parse(db, file).syntax_node();
        for annotation in root.descendants().filter(is_type_region) {
            let shadowed = binder_names(&annotation)
                .iter()
                .any(|binder| binder == name);
            // Inside code a definition is an error and declares nothing.
            let top_level = annotation.parent().as_ref() == Some(&root);
            for node in annotation.descendants() {
                let defines = match node.kind() {
                    TYPE_REF => false,
                    NAME => match node.parent() {
                        Some(parent) if parent.kind() == TYPE_APPLY => false,
                        Some(parent) if parent.kind() == TYPE_DEFINITION => true,
                        Some(parent)
                            if parent.kind() == ANNOTATION_DIRECTIVE
                                && is_type_directive(&parent) =>
                        {
                            true
                        }
                        _ => continue,
                    },
                    _ => continue,
                };
                let Some(token) = child_token(&node, IDENT) else {
                    continue;
                };
                if token.text() != name || (shadowed && !defines) {
                    continue;
                }
                result.push(Occurrence {
                    file,
                    range: token.text_range(),
                    is_declaration: defines && top_level,
                });
            }
        }
    }
    result
}

/// Whether a string token ends with the quote it opened with, unescaped. A raw string's body
/// takes no escapes, and its lexer stops it only at its closer.
fn is_closed_string(text: &str) -> bool {
    if let Some(raw) = text.strip_prefix(['r', 'R']) {
        return raw.len() > 2 && raw.ends_with(['"', '\'']);
    }
    let mut characters = text.chars();
    let (Some(open), Some(close)) = (characters.next(), characters.next_back()) else {
        return false;
    };
    let escapes = characters
        .rev()
        .take_while(|&character| character == '\\')
        .count();
    open == close && escapes % 2 == 0
}

fn string_subscript_completion(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    string_token: &SyntaxToken,
) -> Option<CompletionResult> {
    let position = typing_position(db, file, offset)?;
    let hir = item_hir(db, position.item).as_ref()?;
    let check = item_check(db, position.item)?;

    let string_range = string_token.text_range() - position.item_offset;
    let target = hir
        .expressions()
        .find_map(|expression| match &expression.kind {
            ExpressionKind::Index {
                double: true,
                target,
                arguments,
            } if hir[arguments].iter().any(|argument| {
                argument
                    .value
                    .is_some_and(|value| hir.range(value) == string_range)
            }) =>
            {
                Some(*target)
            }
            _ => None,
        });
    let fields = match target.map(|target| {
        check
            .editor()
            .expression_types
            .get(&target)
            .map(|ty| ty.kind(db))
    }) {
        Some(Some(TyKind::Record(fields) | TyKind::Frame(_, Some(fields), _))) => *fields,
        Some(_) => return None,
        None => dataframe_columns_for(db, file, hir, check, string_range)?,
    };

    let typed = usize::from(offset - string_token.text_range().start());
    let query = string_token.text().get(1..typed).unwrap_or_default();

    let mut renderer = TypeRenderer::default();
    let items = fields
        .iter()
        .filter(|field| search_match(field.name.text(db), query).is_some())
        .map(|field| {
            CompletionItem::new(
                field.name.text(db).to_owned(),
                CompletionKind::Field,
                CompletionSource::Field,
            )
            .with_detail(Some(renderer.render(db, field.ty)))
        })
        .collect();
    finish_completions(items, query, &Usage::none(), false, &|_| false)
}

/// The columns a string names when it is a column argument of a DataFrame verb, such as
/// `DataFrame.select(sales, "price")`, or the name in `Expr.col("price")` inside one. The verb's first
/// argument is the frame whose columns are in scope.
fn dataframe_columns_for<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    hir: &Module,
    check: &ItemCheck<'db>,
    string_range: TextRange,
) -> Option<&'db [RecordField<'db>]> {
    let is_column_string = hir.expressions().any(|expression| match &expression.kind {
        ExpressionKind::Call { callee, arguments } => {
            let in_arguments = |arguments: &[Argument]| {
                arguments.iter().any(|argument| {
                    argument
                        .value
                        .is_some_and(|value| hir.range(value) == string_range)
                })
            };
            match &hir.kind(*callee) {
                ExpressionKind::NameRef(name) if name.as_str() == "Expr.col" => hir[arguments]
                    .first()
                    .is_some_and(|argument| in_arguments(std::slice::from_ref(argument))),
                ExpressionKind::NameRef(name) if is_dataframe_verb(name) => {
                    hir[arguments].get(1..).is_some_and(in_arguments)
                }
                _ => false,
            }
        }
        _ => false,
    });
    if !is_column_string {
        return None;
    }
    let (_, subject) = hir
        .expressions()
        .filter_map(|expression| match &expression.kind {
            ExpressionKind::Call { callee, arguments }
                if expression.range.contains_range(string_range)
                    && matches!(&hir.kind(*callee), ExpressionKind::NameRef(name) if is_dataframe_verb(name)) =>
            {
                let subject = hir[arguments].first()?.value?;
                (!hir.range(subject).contains_range(string_range))
                    .then_some((expression.range.len(), subject))
            }
            _ => None,
        })
        .min_by_key(|(length, _)| *length)?;
    // A frame typed by a named definition, such as a parameter of type `Sales`, has the
    // columns of the definition's body.
    match representation(db, file, *check.editor().expression_types.get(&subject)?).kind(db) {
        TyKind::Frame(_, Some(columns), _) => Some(*columns),
        _ => None,
    }
}

fn is_dataframe_verb(name: &str) -> bool {
    name.split_once('.').is_some_and(|(receiver, _)| {
        matches!(
            receiver,
            "DataFrame" | "LazyFrame" | "GroupBy" | "LazyGroupBy"
        )
    })
}

fn annotation_completion(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    query: &str,
) -> Option<CompletionResult> {
    const PRIMITIVES: &[&str] = &[
        "logical",
        "integer",
        "double",
        "complex",
        "character",
        "raw",
        "list",
        "fn",
        "Any",
        "Unknown",
        "NULL",
    ];
    let mut items: Vec<CompletionItem> = PRIMITIVES
        .iter()
        .filter(|primitive| search_match(primitive, query).is_some())
        .map(|primitive| {
            CompletionItem::new(
                (*primitive).to_owned(),
                CompletionKind::Keyword,
                CompletionSource::Keyword,
            )
        })
        .collect();
    // The project table covers package files only, so a script's own declarations are added.
    let mut definitions: Vec<(String, Ty<'_>, CompletionSource)> =
        project_type_definitions(db, files)
            .iter()
            .map(|(name, definition)| {
                (
                    name.text(db).to_owned(),
                    definition.body,
                    CompletionSource::Global,
                )
            })
            .collect();
    for definition in file_type_definitions(db, file) {
        let label = definition.name.text(db).to_owned();
        if !definitions.iter().any(|(name, _, _)| *name == label) {
            definitions.push((label, definition.body, CompletionSource::Global));
        }
    }
    if let Some(library) = stubs(db) {
        for (name, definition) in &library.type_definitions {
            let label = name.text(db).to_owned();
            if !definitions.iter().any(|(known, _, _)| *known == label) {
                definitions.push((label, definition.body, CompletionSource::Stdlib));
            }
        }
        // A stub class declared with `@type` has a name to spell and no body to show.
        items.extend(
            library
                .nominals
                .iter()
                .filter(|name| {
                    search_match(name, query).is_some()
                        && !definitions
                            .iter()
                            .any(|(known, _, _)| known == name.as_str())
                })
                .map(|name| {
                    CompletionItem::new(
                        name.to_string(),
                        CompletionKind::Variable,
                        CompletionSource::Stdlib,
                    )
                }),
        );
    }
    items.extend(
        definitions
            .into_iter()
            .filter(|(label, _, _)| search_match(label, query).is_some())
            .map(|(label, body, source)| {
                CompletionItem::new(label, CompletionKind::Variable, source)
                    .with_detail(Some(TypeRenderer::default().render(db, body)))
            }),
    );
    finish_completions(items, query, &Usage::none(), false, &|_| false)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum CompletionContext {
    Default,
    /// After `@`: S4 slot names.
    Field,
    /// After `$`: record fields of the extracted value.
    Item,
    /// After `::` / `:::`: the package's exports.
    Namespace {
        package: String,
    },
    /// A bare trailing `:`, either the range operator or half a `::`; stays silent.
    MaybeNamespace,
}

/// R scoping is function-granular: a binding is visible only where its innermost enclosing
/// `FUNCTION_DEF` contains the cursor, so sibling closures' locals do not leak.
fn binding_visible_at(item_node: &SyntaxNode, binding_start: TextSize, cursor: TextSize) -> bool {
    if !item_node.text_range().contains_inclusive(binding_start) {
        return true;
    }
    let covering = match item_node.covering_element(TextRange::empty(binding_start)) {
        SyntaxElement::Node(node) => node,
        SyntaxElement::Token(token) => token.parent().unwrap_or_else(|| item_node.clone()),
    };
    // A body with no braces ends where the function ends, so a cursor there is typing in it.
    covering
        .ancestors()
        .find(|ancestor| ancestor.kind() == FUNCTION_DEF)
        .is_none_or(|function| {
            let range = function.text_range();
            range.contains(cursor)
                || (range.end() == cursor
                    && function
                        .last_token()
                        .is_some_and(|token| token.kind() != R_BRACE))
        })
}

/// Works on raw text so completion still fires mid-edit inside broken code.
fn completion_context(text: &str, offset: TextSize) -> Option<(CompletionContext, String)> {
    let at = usize::from(offset).min(text.len());
    let line_start = text[..at].rfind('\n').map_or(0, |index| index + 1);
    let prefix = &text[line_start..at];

    let mut context = CompletionContext::Default;
    let mut query = String::new();
    let mut word_start_of_previous: Option<usize> = None;
    let mut current_word_start = 0usize;
    let mut previous_char: Option<char> = None;
    let mut number_end = 0usize;
    for (index, character) in prefix.char_indices() {
        if index < number_end {
            previous_char = Some(character);
            continue;
        }
        // A number ends where R's lexer ends it, so `0its` is the number `0i` and then the name
        // `ts`. Only the run a number can span is lexed, to keep the scan linear.
        let rest = &prefix[index..];
        if query.is_empty()
            && (character.is_ascii_digit()
                || character == '.' && rest[1..].starts_with(|next: char| next.is_ascii_digit()))
        {
            let run = rest
                .find(|next: char| {
                    !(next.is_ascii_alphanumeric() || matches!(next, '.' | '+' | '-'))
                })
                .unwrap_or(rest.len());
            let (tokens, _) = lex(&rest[..run]);
            number_end = index + tokens.first().map_or(1, |token| usize::from(token.len));
            context = CompletionContext::Default;
            previous_char = Some(character);
            continue;
        }
        if character.is_alphabetic()
            || character == '.'
            || character == '_'
            || (!query.is_empty() && character.is_numeric())
        {
            if query.is_empty() {
                current_word_start = index;
            }
            query.push(character);
            // A name after a single `:` is a range operand (`1:n`), not a pending `::`.
            if context == CompletionContext::MaybeNamespace {
                context = CompletionContext::Default;
            }
        } else {
            if !query.is_empty() {
                word_start_of_previous = Some(current_word_start);
            }
            context = match character {
                '@' => CompletionContext::Field,
                '$' => CompletionContext::Item,
                ':' => {
                    if previous_char == Some(':') {
                        let package = word_start_of_previous
                            .map(|start| {
                                prefix[start..]
                                    .chars()
                                    .take_while(|next| {
                                        next.is_alphanumeric() || *next == '.' || *next == '_'
                                    })
                                    .collect::<String>()
                            })
                            .unwrap_or_default();
                        CompletionContext::Namespace { package }
                    } else {
                        CompletionContext::MaybeNamespace
                    }
                }
                _ => CompletionContext::Default,
            };
            query.clear();
        }
        previous_char = Some(character);
    }
    Some((context, query))
}

/// The syntactic fallback shared by `@` completion and untyped `$` targets.
fn spelled_completions(
    db: &dyn Db,
    files: ProjectFiles,
    query: &str,
    kind: SyntaxKind,
    source: CompletionSource,
) -> Vec<CompletionItem> {
    let mut labels = BTreeSet::new();
    for &project_file in files.files(db) {
        let spelled = spelled_names(db, project_file);
        let names = match kind {
            AT_EXPR => &spelled.at,
            _ => &spelled.dollar,
        };
        labels.extend(
            names
                .iter()
                .filter(|label| search_match(label, query).is_some())
                .map(String::as_str),
        );
    }
    labels
        .into_iter()
        .map(|label| CompletionItem::new(label.to_owned(), CompletionKind::Field, source))
        .collect()
}

/// Fills the per-file indexes completion reads, so the first completion in a large project does
/// not build them for every file at once.
pub fn warm_completion_indexes(db: &dyn Db, file: SourceFile) {
    global_names(db, file);
    spelled_names(db, file);
}

/// A top-level name a file writes, in item order.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
struct GlobalName<'db> {
    name: String,
    is_function: bool,
    /// `None` for a name a statement item writes (a conditional write inside a top-level `if`),
    /// which completes as a plain variable.
    item: Option<Item<'db>>,
}

/// Memoized per file: reading every item's salsa fields on each request costs milliseconds in
/// a large project, and an edit recomputes only the edited file's names.
#[salsa::tracked(returns(ref))]
fn global_names<'db>(db: &'db dyn Db, file: SourceFile) -> Vec<GlobalName<'db>> {
    let mut names = Vec::new();
    for &item in item_tree(db, file) {
        // An item's code outside function bodies runs at the top level, so an assignment
        // nested in it (`total <- sum(parts <- c(1, 2))`) binds a global too, and so does the
        // rest of a block whose `setGeneric` makes it a function item.
        let naming = item_naming(db, item);
        // So does a `<<-` with no enclosing binding, anywhere, and a top-level loop's variable.
        if let Some(naming) = &naming {
            names.extend(naming.extras().super_globals.iter().map(|name| GlobalName {
                name: name.to_string(),
                is_function: false,
                item: None,
            }));
            names.extend(
                naming
                    .bindings
                    .values()
                    .filter(|info| {
                        info.kind == BindingKind::TopLevel && Some(info.name) != item.name(db)
                    })
                    .map(|info| GlobalName {
                        name: info.name.to_string(),
                        is_function: false,
                        item: None,
                    }),
            );
        }
        let is_function = match *item.kind(db) {
            ItemKind::Function => true,
            ItemKind::Value => false,
            ItemKind::Statement => continue,
        };
        if let Some(name) = item.name(db) {
            names.push(GlobalName {
                name: name.as_str().to_owned(),
                is_function,
                item: Some(item),
            });
        }
    }
    names
}

/// The names a file spells after `@`, `$` and `::`, which untyped completion offers, and how
/// often it spells each name anywhere, which ranks completion. Project-wide searches read it to
/// skip the files that cannot match before they walk a syntax tree.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
struct SpelledNames {
    at: Vec<String>,
    dollar: Vec<String>,
    /// As `(package, name)`.
    namespace: Vec<(String, String)>,
    /// The names of the tags the file spells (`:Some`), sorted.
    tags: Vec<String>,
    /// Every identifier and keyword token, annotations included, without backquotes. Sorted
    /// by name.
    uses: Vec<(String, u32)>,
    /// How often the file calls each name, `f` in `f(x)` or `pkg::f(x)`. Sorted by name.
    calls: Vec<(String, u32)>,
}

/// Memoized per file, so completion does not re-walk every syntax tree in the project.
#[salsa::tracked(returns(ref))]
fn spelled_names(db: &dyn Db, file: SourceFile) -> SpelledNames {
    let mut spelled = SpelledNames {
        at: Vec::new(),
        dollar: Vec::new(),
        namespace: Vec::new(),
        tags: Vec::new(),
        uses: Vec::new(),
        calls: Vec::new(),
    };
    let root = semantics::parse(db, file).syntax_node();
    let mut uses: HashMap<&str, u32> = HashMap::new();
    let mut calls: HashMap<&str, u32> = HashMap::new();
    // The string of `setGeneric("show", ...)` declares the item `show`, and so spells its name.
    let mut declared: Vec<TextSize> = item_spans(db, file)
        .iter()
        .filter_map(|span| Some(span.name_range?.start()))
        .collect();
    declared.sort_unstable();
    let declares_item = |token: &SyntaxToken| {
        let range = token.text_range();
        let next = declared.partition_point(|start| *start < range.start());
        declared.get(next).is_some_and(|start| *start < range.end())
    };
    let tokens: Vec<SyntaxToken> = root
        .descendants_with_tokens()
        .filter_map(SyntaxElement::into_token)
        .filter(|token| {
            token.kind() == IDENT
                || token.kind().is_keyword()
                || matches!(token.kind(), STRING | RAW_STRING)
                    && (is_string_target(token) || declares_item(token))
        })
        .collect();
    for token in &tokens {
        let name = spelled_variable(token.text());
        *uses.entry(name).or_default() += 1;
        if token.kind() == IDENT && is_called_name(token) {
            *calls.entry(name).or_default() += 1;
        }
    }
    for (counts, sorted) in [(uses, &mut spelled.uses), (calls, &mut spelled.calls)] {
        *sorted = counts
            .into_iter()
            .map(|(name, count)| (name.to_owned(), count))
            .collect();
        sorted.sort_unstable();
    }
    for node in root.descendants() {
        if is_tag_node(node.kind())
            && let Some(name) = child_node(&node, NAME)
        {
            spelled.tags.push(name.text().to_string());
        }
        // The spelled name is the NAME after the operator; the receiver can be a NAME too, and is
        // the only one while the name after `$` is still unwritten.
        let Some(name) = node
            .children_with_tokens()
            .skip_while(|element| !matches!(element.kind(), DOLLAR | AT | COLON2 | COLON3))
            .filter_map(SyntaxElement::into_node)
            .find(|child| child.kind() == NAME)
        else {
            continue;
        };
        let name = name.text().to_string();
        match node.kind() {
            AT_EXPR => spelled.at.push(name),
            DOLLAR_EXPR => spelled.dollar.push(name),
            NAMESPACE_EXPR => {
                if let Some(package) = node.children().find(|child| child.kind() == NAME) {
                    spelled.namespace.push((package.text().to_string(), name));
                }
            }
            _ => {}
        }
    }
    for names in [&mut spelled.at, &mut spelled.dollar, &mut spelled.tags] {
        names.sort_unstable();
        names.dedup();
    }
    spelled.namespace.sort_unstable();
    spelled.namespace.dedup();
    spelled
}

/// The variable a token spells: a quoted name or a raw string without its delimiters, and a
/// `..name` read as `name`.
pub(crate) fn spelled_variable(text: &str) -> &str {
    let raw = text
        .strip_prefix(['r', 'R'])
        .is_some_and(|rest| rest.starts_with(['"', '\'']));
    let name = if raw {
        raw_string_content(text)
    } else {
        text.trim_matches(['`', '"', '\''])
    };
    dot_dot_variable(name).unwrap_or(name)
}

/// Whether `token` is the string of `"x" <- 1`, which spells the variable `x`.
fn is_string_target(token: &SyntaxToken) -> bool {
    token
        .parent()
        .filter(|literal| literal.kind() == LITERAL)
        .is_some_and(|literal| {
            literal
                .parent()
                .and_then(BinaryExpr::cast)
                .and_then(|binary| match binary.operator()?.kind() {
                    LESS_MINUS | LESS2_MINUS | EQ => binary.lhs(),
                    MINUS_GREATER | MINUS_GREATER2 => binary.rhs(),
                    _ => None,
                })
                .is_some_and(|target| target == literal)
        })
}

/// Files per [`chunk_uses`] sum.
const USE_CHUNK_FILES: usize = 32;

/// How often one chunk of the project's files spells each name, summed over [`spelled_names`].
/// A keystroke changes its file's counts, so a single project-wide sum would be redone over
/// every file on every completion; a chunk is redone over its own files only, and a lookup adds
/// up one count per chunk.
/// `with_tests` false leaves out testthat files ([`Usage::calls`] says why).
#[salsa::tracked(returns(ref))]
fn chunk_uses(db: &dyn Db, files: ProjectFiles, chunk: usize, with_tests: bool) -> NameUses {
    let mut uses = NameUses {
        spelled: HashMap::new(),
        called: HashMap::new(),
    };
    for &file in files
        .files(db)
        .iter()
        .skip(chunk * USE_CHUNK_FILES)
        .take(USE_CHUNK_FILES)
        .filter(|file| with_tests || !is_test_kind(*file.kind(db)))
    {
        let names = spelled_names(db, file);
        for (totals, counts) in [
            (&mut uses.spelled, &names.uses),
            (&mut uses.called, &names.calls),
        ] {
            for (name, count) in counts {
                match totals.get_mut(name.as_str()) {
                    Some(total) => *total += count,
                    None => {
                        totals.insert(name.clone(), *count);
                    }
                }
            }
        }
    }
    uses
}

#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
struct NameUses {
    spelled: HashMap<String, u32>,
    called: HashMap<String, u32>,
}

/// `f` in `f(x)` or in `pkg::f(x)`.
fn is_called_name(token: &SyntaxToken) -> bool {
    let Some(name) = token.parent().filter(|name| name.kind() == NAME) else {
        return false;
    };
    let head = match name.parent() {
        // `pkg` in `pkg::f()` is not called; `f` is.
        Some(parent) if parent.kind() == NAMESPACE_EXPR => {
            if parent
                .children()
                .filter(|child| child.kind() == NAME)
                .last()
                != Some(name)
            {
                return false;
            }
            parent
        }
        _ => name,
    };
    head.parent()
        .is_some_and(|call| call.kind() == CALL_EXPR && call.first_child().as_ref() == Some(&head))
}

fn dollar_completions(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
    query: &str,
) -> Vec<CompletionItem> {
    let typed = (|| {
        let position = typing_position(db, file, offset)?;
        let hir = item_hir(db, position.item).as_ref()?;
        let check = item_check(db, position.item)?;
        let (_, target) = hir
            .expressions()
            .filter_map(|expression| match &expression.kind {
                ExpressionKind::Field { target, .. }
                    if !expression.range.is_empty()
                        && expression.range.contains_inclusive(position.relative) =>
                {
                    Some((expression.range, *target))
                }
                _ => None,
            })
            .min_by_key(|(range, _)| range.len())?;
        let target_ty = representation(db, file, *check.editor().expression_types.get(&target)?);
        let fields: Vec<(&str, Ty<'_>)> = match target_ty.kind(db) {
            TyKind::Record(fields) | TyKind::Frame(_, Some(fields), _) => fields
                .iter()
                .map(|field| (field.name.text(db), field.ty))
                .collect(),
            TyKind::NativeRecord(fields, _) => fields
                .iter()
                .map(|field| (field.name.text(db), field.ty))
                .collect(),
            // A value whose type says it has no `$` fields completes nothing; only an untyped one
            // falls back to the field names the project spells.
            TyKind::NativeTuple(_) | TyKind::Tag(..) => Vec::new(),
            TyKind::Scalar(_) | TyKind::Vector(_) | TyKind::Function(_) | TyKind::Null => {
                Vec::new()
            }
            _ => return None,
        };
        let mut renderer = TypeRenderer::default();
        Some(
            fields
                .into_iter()
                .map(|(name, ty)| {
                    CompletionItem::new(
                        written_name(name).into_owned(),
                        CompletionKind::Field,
                        CompletionSource::Field,
                    )
                    .with_detail(Some(renderer.render(db, ty)))
                })
                .filter(|item| search_match(&item.label, query).is_some())
                .collect::<Vec<_>>(),
        )
    })();
    if let Some(items) = typed {
        return items;
    }
    // An untyped receiver offers the fields its constructions declare first, then every name the
    // project spells after `$`, since R code adds fields that no construction shows.
    let mut items: Vec<CompletionItem> = (|| {
        let position = typing_position(db, file, offset)?;
        let hir = item_hir(db, position.item).as_ref()?;
        let field = hir
            .expressions()
            .enumerate()
            .filter(|(_, expression)| {
                matches!(expression.kind, ExpressionKind::Field { at: false, .. })
                    && !expression.range.is_empty()
                    && expression.range.contains_inclusive(position.relative)
            })
            .min_by_key(|(_, expression)| expression.range.len())
            .map(|(index, _)| ExprId::new(index))?;
        let names = fields::receiver_fields(db, files, position.item, field)?;
        Some(
            names
                .into_iter()
                .filter(|name| search_match(name.as_str(), query).is_some())
                .map(|name| {
                    CompletionItem::new(
                        written_name(name.as_str()).into_owned(),
                        CompletionKind::Field,
                        CompletionSource::Field,
                    )
                })
                .collect(),
        )
    })()
    .unwrap_or_default();
    items.extend(spelled_completions(
        db,
        files,
        query,
        DOLLAR_EXPR,
        CompletionSource::Spelled,
    ));
    items
}

/// What `$` reads on a nominal value: its definition's body, as the checker projects it.
fn representation<'db>(db: &'db dyn Db, file: SourceFile, ty: Ty<'db>) -> Ty<'db> {
    let mut current = ty;
    // Bounded, because a definition may name another definition as its whole body.
    for _ in 0..16 {
        let TyKind::Named(name, arguments) = current.kind(db) else {
            break;
        };
        let Some(definition) = TypeDefinitions::of(db, file).get(db, *name) else {
            break;
        };
        if definition.parameters.len() != arguments.len() {
            break;
        }
        current = apply_definition(db, definition, arguments);
    }
    current
}

/// After a lone `:` that starts a tag. Inside a `match` pattern it offers the tags the value at
/// that position can hold, nested payloads included; elsewhere it offers every tag the project
/// and the standard library spell. `::` is a namespace and `1:n` is a range, so neither
/// completes tags.
fn tag_completions(
    db: &dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
    query: &str,
) -> Option<Vec<CompletionItem>> {
    let text = file.text(db);
    let before = text.get(..usize::from(offset).checked_sub(query.len())?)?;
    let operand = before.strip_suffix(':')?;
    if operand
        .chars()
        .next_back()
        .is_some_and(|previous| previous.is_alphanumeric() || "_.:)]'\"`".contains(previous))
    {
        return None;
    }
    let word_start = TextSize::from(before.len() as u32);
    if let Some(subject) = pattern_subject(db, file, word_start) {
        let mut renderer = TypeRenderer::default();
        let items: Vec<CompletionItem> = subject
            .types
            .into_iter()
            .filter_map(|member| {
                let TyKind::Tag(name, _) = member.kind(db) else {
                    return None;
                };
                Some(
                    CompletionItem::new(
                        name.text(db).to_owned(),
                        CompletionKind::Tag,
                        CompletionSource::Field,
                    )
                    .with_detail(Some(renderer.render(db, member))),
                )
            })
            .filter(|item| search_match(&item.label, query).is_some())
            .collect();
        if !items.is_empty() {
            return Some(items);
        }
    }
    let mut names = BTreeSet::new();
    for &project_file in files.files(db) {
        if project_file != file {
            names.extend(spelled_names(db, project_file).tags.iter().cloned());
            continue;
        }
        // The half-typed tag under the cursor is not a suggestion for itself, so the file being
        // edited is walked rather than read from its memo.
        let root = semantics::parse(db, project_file).syntax_node();
        names.extend(
            root.descendants()
                .filter(|node| is_tag_node(node.kind()))
                .filter_map(|node| child_node(&node, NAME))
                .filter(|name| name.text_range().start() != word_start)
                .map(|name| name.text().to_string()),
        );
    }
    if let Some(sources) = StubSources::try_get(db) {
        for (_, source) in sources.sources(db).iter() {
            names.extend(spelled_tags(source));
        }
    }
    Some(
        names
            .into_iter()
            .filter(|name| search_match(name, query).is_some())
            .map(|name| CompletionItem::new(name, CompletionKind::Tag, CompletionSource::Field))
            .collect(),
    )
}

/// Tag names a stub spells as `:Name` in a type: after a space or an opening bracket, so a
/// method name such as `-:base` is not mistaken for one.
fn spelled_tags(text: &str) -> impl Iterator<Item = String> + '_ {
    text.match_indices(':').filter_map(|(at, _)| {
        let preceding = text[..at].chars().next_back()?;
        if !(preceding.is_whitespace() || "({[|,<".contains(preceding)) {
            return None;
        }
        let name: String = text[at + 1..]
            .chars()
            .take_while(|next| next.is_alphanumeric() || *next == '_')
            .collect();
        name.chars()
            .next()
            .is_some_and(char::is_alphabetic)
            .then_some(name)
    })
}

/// Inside a `match` pattern, completion offers only what the pattern can name: field names of the
/// record a payload or record pattern matches. A binding introduces a fresh name, so it offers
/// nothing at all rather than the R names in scope.
fn pattern_completions(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    query: &str,
) -> Option<Vec<CompletionItem>> {
    let word_start = offset.checked_sub(TextSize::from(query.len() as u32))?;
    let root = semantics::parse(db, file).syntax_node();
    let anchor = pattern_anchor(&root, word_start, query)?;
    pattern_arm(&anchor, word_start)?;
    let Some(list) = anchor
        .parent_ancestors()
        .take_while(|ancestor| ancestor.kind() != MATCH_ARM)
        .find(|ancestor| ancestor.kind() == PATTERN_LIST)
    else {
        return Some(Vec::new());
    };
    let item = list
        .children()
        .find(|child| child.text_range().contains_inclusive(word_start));
    let at_name = match item.as_ref().map(SyntaxNode::kind) {
        None | Some(PATTERN_BIND) => true,
        Some(PATTERN_FIELD) => item
            .as_ref()
            .and_then(|field| child_token(field, EQ))
            .is_none_or(|equals| word_start <= equals.text_range().start()),
        _ => false,
    };
    if !at_name {
        return Some(Vec::new());
    }
    let Some(subject) = pattern_subject_of_list(db, file, &list, word_start) else {
        return Some(Vec::new());
    };
    let named: Vec<String> = list
        .children()
        .filter(|child| child.kind() == PATTERN_FIELD && Some(child) != item.as_ref())
        .filter_map(|field| child_node(&field, NAME))
        .map(|name| name.text().to_string())
        .collect();
    let mut renderer = TypeRenderer::default();
    let mut items = Vec::new();
    for member in subject.types {
        let TyKind::NativeRecord(fields, _) = member.kind(db) else {
            continue;
        };
        for field in fields.iter() {
            let name = field.name.text(db);
            if named.iter().any(|used| used == name) {
                continue;
            }
            items.push(
                CompletionItem::new(
                    written_name(name).into_owned(),
                    CompletionKind::Field,
                    CompletionSource::Field,
                )
                .with_detail(Some(renderer.render(db, field.ty))),
            );
        }
    }
    Some(
        items
            .into_iter()
            .filter(|item| search_match(&item.label, query).is_some())
            .collect(),
    )
}

/// The token completion is anchored on: the word being typed, or the token just before an empty
/// one.
fn pattern_anchor(root: &SyntaxNode, word_start: TextSize, query: &str) -> Option<SyntaxToken> {
    let at = root.token_at_offset(word_start);
    if query.is_empty() {
        at.left_biased()
    } else {
        at.right_biased()
    }
}

/// The `match` arm whose pattern holds the position: before its `=>`, or anywhere in an arm that
/// does not have one yet. A guard is an expression, not part of the pattern.
fn pattern_arm(anchor: &SyntaxToken, word_start: TextSize) -> Option<SyntaxNode> {
    let arm = anchor
        .parent_ancestors()
        .take_while(|ancestor| !matches!(ancestor.kind(), MATCH_EXPR | FUNCTION_DEF | MATCH_GUARD))
        .find(|ancestor| ancestor.kind() == MATCH_ARM)?;
    child_token(&arm, FAT_ARROW)
        .is_none_or(|arrow| word_start <= arrow.text_range().start())
        .then_some(arm)
}

/// The possible types of the value a pattern position matches, as union members.
struct PatternSubject<'db> {
    types: Vec<Ty<'db>>,
}

/// One step from a pattern down to a position nested inside it.
enum PatternStep {
    Payload(String),
    Item(usize),
    Field(String),
}

/// The value a tag typed at `word_start` would match, followed from the scrutinee's type down
/// the pattern's syntax. Following the syntax rather than the checked pattern keeps this working
/// in the half-typed patterns completion runs on, which the checker cannot match.
fn pattern_subject(
    db: &dyn Db,
    file: SourceFile,
    word_start: TextSize,
) -> Option<PatternSubject<'_>> {
    let root = semantics::parse(db, file).syntax_node();
    let anchor = root.token_at_offset(word_start).left_biased()?;
    let arm = pattern_arm(&anchor, word_start)?;
    let mut steps = Vec::new();
    for list in anchor
        .parent_ancestors()
        .take_while(|ancestor| ancestor != &arm)
        .filter(|ancestor| ancestor.kind() == PATTERN_LIST)
    {
        steps.push(list_item_step(&list, word_start));
        steps.extend(list_payload_step(&list));
    }
    steps.reverse();
    subject_along(db, file, &arm, &steps)
}

/// The value a pattern list as a whole matches: the record whose fields its names may spell.
fn pattern_subject_of_list<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    list: &SyntaxNode,
    word_start: TextSize,
) -> Option<PatternSubject<'db>> {
    let arm = list
        .ancestors()
        .find(|ancestor| ancestor.kind() == MATCH_ARM)?;
    let mut steps: Vec<PatternStep> = list_payload_step(list).into_iter().collect();
    for outer in list
        .ancestors()
        .skip(1)
        .take_while(|ancestor| ancestor != &arm)
        .filter(|ancestor| ancestor.kind() == PATTERN_LIST)
    {
        steps.push(list_item_step(&outer, word_start));
        steps.extend(list_payload_step(&outer));
    }
    steps.reverse();
    subject_along(db, file, &arm, &steps)
}

fn list_item_step(list: &SyntaxNode, word_start: TextSize) -> PatternStep {
    let field = list.children().find(|child| {
        child.kind() == PATTERN_FIELD && child.text_range().contains_inclusive(word_start)
    });
    if let Some(name) = field.and_then(|field| child_node(&field, NAME)) {
        return PatternStep::Field(name.text().to_string());
    }
    let index = list
        .children_with_tokens()
        .filter(|element| element.kind() == COMMA && element.text_range().end() <= word_start)
        .count();
    PatternStep::Item(index)
}

fn list_payload_step(list: &SyntaxNode) -> Option<PatternStep> {
    let tag = list
        .parent()
        .filter(|parent| parent.kind() == PATTERN_TAG)?;
    Some(PatternStep::Payload(
        child_node(&tag, NAME)?.text().to_string(),
    ))
}

fn subject_along<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    arm: &SyntaxNode,
    steps: &[PatternStep],
) -> Option<PatternSubject<'db>> {
    let match_node = arm
        .ancestors()
        .find(|ancestor| ancestor.kind() == MATCH_EXPR)?;
    let position = position_in_item(db, file, match_node.text_range().start())?;
    let hir = item_hir(db, position.item).as_ref()?;
    let check = item_check(db, position.item)?;
    let match_range = match_node.text_range() - position.item_offset;
    let scrutinee = hir
        .expressions()
        .find_map(|expression| match &expression.kind {
            ExpressionKind::Match { scrutinee, .. } if expression.range == match_range => {
                Some(*scrutinee)
            }
            _ => None,
        })?;
    let types = descend(db, *check.editor().expression_types.get(&scrutinee)?, steps);
    Some(PatternSubject { types })
}

/// The union members of the value at `steps` below a value of type `ty`, the type a pattern or
/// literal position nested inside it has.
fn descend<'db>(db: &'db dyn Db, ty: Ty<'db>, steps: &[PatternStep]) -> Vec<Ty<'db>> {
    let mut types = union_members(db, ty);
    for step in steps {
        types = types
            .into_iter()
            .filter_map(|member| match (step, member.kind(db)) {
                (PatternStep::Payload(name), TyKind::Tag(tag, payload)) if tag.text(db) == name => {
                    *payload
                }
                (PatternStep::Item(index), TyKind::NativeTuple(items)) => {
                    items.get(*index).copied()
                }
                (PatternStep::Field(name), TyKind::NativeRecord(fields, _)) => fields
                    .iter()
                    .find(|field| field.name.text(db) == name)
                    .map(|field| field.ty),
                _ => None,
            })
            .flat_map(|ty| union_members(db, ty))
            .collect();
    }
    types
}

/// A nominal type's members are its representation's: `type Shape = :Circle(..) | :Empty`
/// matches and builds the same tags as the union it names.
fn union_members<'db>(db: &'db dyn Db, ty: Ty<'db>) -> Vec<Ty<'db>> {
    match ty.kind(db) {
        TyKind::Union(members) => members
            .iter()
            .flat_map(|&member| union_members(db, member))
            .collect(),
        TyKind::Named(name, arguments) => {
            let representation = ProjectFiles::try_get(db).and_then(|files| {
                let definition = project_type_definitions(db, files).get(name)?;
                Some(apply_definition(db, definition, arguments))
            });
            match representation {
                Some(representation) if representation != ty => union_members(db, representation),
                _ => vec![ty],
            }
        }
        _ => vec![ty],
    }
}

/// With nothing to check it against, `:Circle(|)` builds the payload that the project's type
/// definitions declare for `:Circle`.
fn declared_payloads<'db>(db: &'db dyn Db, container: &SyntaxNode) -> Vec<Ty<'db>> {
    let Some(tag) = container
        .parent()
        .filter(|parent| parent.kind() == TAG_EXPR)
    else {
        return Vec::new();
    };
    let (Some(name), Some(files)) = (child_node(&tag, NAME), ProjectFiles::try_get(db)) else {
        return Vec::new();
    };
    let steps = [PatternStep::Payload(name.text().to_string())];
    project_type_definitions(db, files)
        .values()
        .flat_map(|definition| descend(db, definition.body, &steps))
        .collect()
}

/// Field names inside a record literal, `(amount = 1, |)`, or a tag's payload, `:Circle(|)`,
/// come from the type the literal is checked against: an annotated binding's, a parameter's or
/// a nominal constructor's. The literal is followed by its syntax, as in a pattern, because the
/// half-typed literal completion runs on does not check.
fn literal_field_completions(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    query: &str,
) -> Option<Vec<CompletionItem>> {
    let word_start = offset.checked_sub(TextSize::from(query.len() as u32))?;
    let root = semantics::parse(db, file).syntax_node();
    let anchor = pattern_anchor(&root, word_start, query)?;
    let container = anchor
        .parent_ancestors()
        .find(|ancestor| matches!(ancestor.kind(), ARGUMENT_LIST | PAREN_EXPR))?;
    let named = match container.kind() {
        // `(am|` is a parenthesized name until the first `=` makes it a record.
        PAREN_EXPR => {
            let inner = container.children().next();
            if inner.as_ref().is_some_and(|inner| inner.kind() != NAME) {
                return None;
            }
            Vec::new()
        }
        _ => {
            let literal = container.parent()?;
            if !matches!(literal.kind(), RECORD_EXPR | TAG_EXPR) {
                return None;
            }
            let current = container
                .children()
                .filter(|child| child.kind() == ARGUMENT)
                .find(|argument| argument.text_range().contains_inclusive(word_start));
            let at_name = current.as_ref().is_none_or(|argument| {
                child_token(argument, EQ)
                    .is_none_or(|equals| word_start <= equals.text_range().start())
            });
            if !at_name {
                return None;
            }
            let named: Vec<String> = container
                .children()
                .filter(|child| child.kind() == ARGUMENT && Some(child) != current.as_ref())
                .filter(|argument| child_token(argument, EQ).is_some())
                .filter_map(|argument| child_node(&argument, NAME))
                .map(|name| name.text().to_string())
                .collect();
            named
        }
    };
    // Every item of a record literal is named, so its name positions never take R's globals;
    // a tag's payload or a parenthesized name may still be a value.
    let in_record = container
        .parent()
        .is_some_and(|parent| parent.kind() == RECORD_EXPR);
    let fields: Vec<CompletionItem> = literal_expected_fields(db, file, &container)
        .into_iter()
        .filter(|item| !named.contains(&item.label))
        .filter(|item| search_match(&item.label, query).is_some())
        .collect();
    if fields.is_empty() && !in_record {
        return None;
    }
    Some(fields)
}

/// The fields the record at `container` (a literal's item list, or a parenthesized name) is
/// expected to have, walking out through enclosing literals to the one the checker recorded an
/// expectation for and back down along the same steps.
fn literal_expected_fields(
    db: &dyn Db,
    file: SourceFile,
    container: &SyntaxNode,
) -> Vec<CompletionItem> {
    let Some(position) = position_in_item(db, file, container.text_range().start()) else {
        return Vec::new();
    };
    let Some(hir) = item_hir(db, position.item).as_ref() else {
        return Vec::new();
    };
    let Some(check) = item_check(db, position.item) else {
        return Vec::new();
    };
    let expectation_at = |node: &SyntaxNode| {
        let range = node.text_range() - position.item_offset;
        hir.expressions()
            .enumerate()
            .filter(|(_, expression)| expression.range == range)
            .find_map(|(index, _)| check.editor().literal_expectations.get(&ExprId::new(index)))
            .copied()
    };

    let mut steps = Vec::new();
    let mut list = container.clone();
    let expected = (|| loop {
        let literal = if list.kind() == PAREN_EXPR {
            list.clone()
        } else {
            let literal = list.parent()?;
            if literal.kind() == TAG_EXPR {
                steps.push(PatternStep::Payload(
                    child_node(&literal, NAME)?.text().to_string(),
                ));
            }
            literal
        };
        if let Some(expected) = expectation_at(&literal) {
            return Some(expected);
        }
        let mut outer = literal.parent()?;
        while outer.kind() == PAREN_EXPR {
            outer = outer.parent()?;
        }
        if outer.kind() != ARGUMENT {
            return None;
        }
        list = outer.parent()?;
        if !matches!(list.parent()?.kind(), RECORD_EXPR | TUPLE_EXPR | TAG_EXPR) {
            return None;
        }
        steps.push(
            match child_node(&outer, NAME).filter(|_| child_token(&outer, EQ).is_some()) {
                Some(name) => PatternStep::Field(name.text().to_string()),
                None => PatternStep::Item(
                    list.children()
                        .filter(|child| child.kind() == ARGUMENT)
                        .take_while(|child| child != &outer)
                        .count(),
                ),
            },
        );
    })();
    let members = match expected {
        Some(expected) => {
            steps.reverse();
            descend(db, expected, &steps)
        }
        None => declared_payloads(db, container),
    };

    let mut renderer = TypeRenderer::default();
    let mut items = Vec::new();
    for member in members {
        let TyKind::NativeRecord(fields, _) = member.kind(db) else {
            continue;
        };
        for field in fields.iter() {
            let name = field.name.text(db);
            if items.iter().any(|item: &CompletionItem| item.label == name) {
                continue;
            }
            items.push(
                CompletionItem::new(
                    written_name(name).into_owned(),
                    CompletionKind::Field,
                    CompletionSource::Field,
                )
                .with_detail(Some(renderer.render(db, field.ty))),
            );
        }
    }
    items
}

/// Inside the brackets of a frame query, `x[i, j, by]`, column names are in scope as variables,
/// and so are the query's own symbols such as `.N` and `.SD`.
fn frame_query_completions(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    query: &str,
) -> Vec<CompletionItem> {
    let columns = (|| {
        let position = typing_position(db, file, offset)?;
        let hir = item_hir(db, position.item).as_ref()?;
        let check = item_check(db, position.item)?;
        let target = hir
            .expressions()
            .filter_map(|expression| match &expression.kind {
                ExpressionKind::Index {
                    double: false,
                    target,
                    ..
                } if expression.range.contains(position.relative)
                    && hir.range(*target).end() < position.relative =>
                {
                    Some((expression.range.len(), *target))
                }
                _ => None,
            })
            .min_by_key(|(length, _)| *length)
            .map(|(_, target)| target)?;
        let TyKind::Frame(_, Some(columns), _) =
            check.editor().expression_types.get(&target)?.kind(db)
        else {
            return None;
        };
        let mut renderer = TypeRenderer::default();
        Some(
            columns
                .iter()
                .map(|column| {
                    CompletionItem::new(
                        written_name(column.name.text(db)).into_owned(),
                        CompletionKind::Field,
                        CompletionSource::Local,
                    )
                    .with_detail(Some(renderer.render(db, column.ty)))
                })
                .collect::<Vec<_>>(),
        )
    })();
    let Some(mut items) = columns else {
        return Vec::new();
    };
    items.extend(FRAME_QUERY_SYMBOLS.iter().map(|(name, detail)| {
        CompletionItem::new(
            (*name).to_owned(),
            CompletionKind::Variable,
            CompletionSource::Local,
        )
        .with_detail(Some((*detail).to_owned()))
    }));
    items.retain(|item| search_match(&item.label, query).is_some());
    items
}

const FRAME_QUERY_SYMBOLS: &[(&str, &str)] = &[
    (".N", "the number of rows in the group"),
    (".SD", "the group's rows, as a frame"),
    (".I", "the group's row numbers in the whole frame"),
    (".GRP", "the group's number"),
    (".NGRP", "the number of groups"),
    (".BY", "the group's `by` values"),
];

fn namespace_completions(
    db: &dyn Db,
    files: ProjectFiles,
    package: &str,
    query: &str,
    installed: &mut dyn Installed,
) -> Vec<CompletionItem> {
    let mut items = Vec::new();
    let stub_exports =
        stubs(db).and_then(|library| Some((library, library.exports_by_namespace.get(package)?)));
    if stub_exports.is_none()
        && !is_own_package(db, package)
        && let Some(exports) = installed.exports(package)
    {
        items.extend(installed_completions(package, &exports, query));
    }
    if let Some((library, exports)) = stub_exports {
        items.extend(
            exports
                .iter()
                .filter(|name| search_match(name, query).is_some())
                .map(|name| {
                    let label = written_name(name.as_str()).into_owned();
                    match library
                        .schemes
                        .get(name)
                        .and_then(|schemes| schemes.first())
                    {
                        Some(scheme) => scheme_completion(db, label, scheme)
                            .with_doc(library.documentation.get(name).cloned()),
                        None => CompletionItem::new(
                            label,
                            CompletionKind::Variable,
                            CompletionSource::Stdlib,
                        ),
                    }
                }),
        );
    }
    // The spelled names add what the project reads from a package that is not installed here,
    // and the internals read through `:::`.
    for &project_file in files.files(db) {
        let spelled = &spelled_names(db, project_file).namespace;
        let start =
            spelled.partition_point(|(spelled_package, _)| spelled_package.as_str() < package);
        items.extend(
            spelled
                .get(start..)
                .unwrap_or_default()
                .iter()
                .take_while(|(spelled_package, _)| spelled_package == package)
                .filter(|(_, name)| search_match(name, query).is_some())
                .map(|(_, name)| {
                    CompletionItem::new(
                        name.clone(),
                        CompletionKind::Variable,
                        CompletionSource::Spelled,
                    )
                }),
        );
    }
    items
}

/// The exports of an installed package the stubs do not declare, completed untyped. As for
/// manifest-only names, a non-syntactic name is skipped because a bare reference needs
/// backticks.
fn installed_completions(package: &str, exports: &[String], query: &str) -> Vec<CompletionItem> {
    exports
        .iter()
        .filter(|name| is_syntactic_name(name) && search_match(name, query).is_some())
        .map(|name| {
            CompletionItem::new(
                name.clone(),
                CompletionKind::Variable,
                CompletionSource::Stdlib,
            )
            .with_doc(Some(format!("From the installed `{package}` package.")))
        })
        .collect()
}

/// The packages whose exports a bare name can reach that only the installed library describes:
/// those the project's `NAMESPACE` imports whole or that a project file attaches, minus the
/// project's own package and every package the stubs declare.
fn installed_search_path(db: &dyn Db) -> Vec<String> {
    let Some(metadata) = PackageMetadata::try_get(db) else {
        return Vec::new();
    };
    let library = stubs(db);
    let mut packages: Vec<String> = Vec::new();
    let imported = metadata
        .imports(db)
        .iter()
        .filter(|(_, imported)| imported.is_none())
        .map(|(package, _)| package);
    for package in imported.chain(metadata.attached(db)) {
        if !packages.contains(package)
            && !is_own_package(db, package)
            && !library.is_some_and(|library| library.knows_namespace(package))
        {
            packages.push(package.clone());
        }
    }
    packages
}

/// The packages the project already reads with `::`, completed as the start of a `pkg::name`.
fn package_completions(db: &dyn Db, files: ProjectFiles, query: &str) -> Vec<CompletionItem> {
    let mut packages: BTreeSet<&str> = BTreeSet::new();
    for &project_file in files.files(db) {
        packages.extend(
            spelled_names(db, project_file)
                .namespace
                .iter()
                .map(|(package, _)| package.as_str())
                .filter(|package| search_match(package, query).is_some()),
        );
    }
    packages
        .into_iter()
        .map(|package| {
            CompletionItem::new(
                package.to_owned(),
                CompletionKind::Package,
                CompletionSource::Package,
            )
        })
        .collect()
}

/// A one-letter query fuzzy-matches nearly every global in a large project, so only the
/// first [`COMPLETION_LIMIT`] are selected and sorted, without allocating a key per candidate.
///
/// Within a match tier and a [`CompletionSource::group`], names the project spells more often
/// rank first, counting nearer uses more: in R a call to `return` or `is.null` is far more
/// likely than the alphabetically first global that shares the prefix. When a `(` follows the
/// cursor, how often the project calls a name ranks first, because the names a project spells
/// most are its data (`req`, `resp`), which it seldom calls. Ahead of those counts, a name whose
/// type `mismatches` the place it is typed sorts after the names that fit; that is judged only
/// for the names that survive truncation.
fn finish_completions(
    items: Vec<CompletionItem>,
    query: &str,
    usage: &Usage<'_>,
    called: bool,
    mismatches: &dyn Fn(&CompletionItem) -> bool,
) -> Option<CompletionResult> {
    let labels: HashSet<&str> = if called {
        items.iter().map(|item| item.label.as_str()).collect()
    } else {
        HashSet::new()
    };
    let mut ranked: Vec<(Option<MatchScore>, u8, bool, UseRank, usize)> = {
        let mut seen: HashSet<&str> = HashSet::with_capacity(items.len());
        items
            .iter()
            .enumerate()
            // The word being typed is spelled once, at the cursor, and is no completion of
            // itself. Dropped before deduplication, so a stub of the same name still completes.
            .filter(|(_, item)| {
                item.label.trim_matches('`') != query
                    || usage.project_count(query) > 1
                    || !item.source.is_spelled_in_project()
            })
            .filter(|(_, item)| seen.insert(item.label.as_str()))
            .map(|(index, item)| {
                let name = item.label.trim_matches('`');
                let calls = if called { usage.call_count(name) } else { 0 };
                // A project function named `generic.class` beside a `generic` is an S3 method,
                // which code calls through its generic, not by name.
                let method = called
                    && item.source == CompletionSource::Global
                    && name
                        .match_indices('.')
                        .any(|(dot, _)| labels.contains(&name[..dot]));
                (
                    search_match(&item.label, query),
                    item.source.group(called),
                    false,
                    (method, Reverse(calls), Reverse(usage.count(name))),
                    index,
                )
            })
            .collect()
    };
    let order = |left: &(Option<MatchScore>, u8, bool, UseRank, usize),
                 right: &(Option<MatchScore>, u8, bool, UseRank, usize)| {
        let (Some(left_item), Some(right_item)) = (items.get(left.4), items.get(right.4)) else {
            return left.4.cmp(&right.4);
        };
        (left.0, left.1, left.2, left.3)
            .cmp(&(right.0, right.1, right.2, right.3))
            .then(left_item.source.cmp(&right_item.source))
            .then_with(|| {
                left_item
                    .label
                    .chars()
                    .flat_map(char::to_lowercase)
                    .cmp(right_item.label.chars().flat_map(char::to_lowercase))
            })
            .then_with(|| left_item.label.cmp(&right_item.label))
    };
    let is_incomplete = ranked.len() > COMPLETION_LIMIT;
    if is_incomplete {
        ranked.select_nth_unstable_by(COMPLETION_LIMIT, order);
        ranked.truncate(COMPLETION_LIMIT);
    }
    // Judging a candidate's type can type-check its item, so only the names that survive
    // truncation are judged.
    for entry in &mut ranked {
        entry.2 = items.get(entry.4).is_some_and(mismatches);
    }
    ranked.sort_by(order);
    let mut slots: Vec<Option<CompletionItem>> = items.into_iter().map(Some).collect();
    let items: Vec<CompletionItem> = ranked
        .into_iter()
        .filter_map(|(_, _, _, _, index)| slots.get_mut(index).and_then(Option::take))
        .collect();
    (!items.is_empty()).then_some(CompletionResult {
        items,
        is_incomplete,
    })
}

/// S3 methods last, then calls and spellings, both descending.
type UseRank = (bool, Reverse<u32>, Reverse<u32>);

/// The type the expression being typed at `offset` should have, where the code around it says:
/// the condition of an `if` or `while` and an operand of `!`, `&&` or `||` take a logical, and an
/// argument takes the type its global or library callee declares, in an annotation or a stub, for
/// the parameter it fills.
/// The expression is the name the cursor is in or, when that name is called, the call.
fn expected_type<'db>(db: &'db dyn Db, file: SourceFile, offset: TextSize) -> Option<Ty<'db>> {
    let position = typing_position(db, file, offset)?;
    let hir = item_hir(db, position.item).as_ref()?;
    let name = hir
        .expression_ids()
        .filter(|&id| {
            matches!(hir.kind(id), ExpressionKind::NameRef(_))
                && hir.range(id).contains_inclusive(position.relative)
        })
        .min_by_key(|&id| hir.range(id).len())?;
    let target = hir
        .expression_ids()
        .find(|&id| matches!(hir.kind(id), ExpressionKind::Call { callee, .. } if *callee == name))
        .unwrap_or(name);
    let logical = || Some(Ty::new(db, TyKind::Scalar(Atomic::Logical)));
    for id in hir.expression_ids() {
        match hir.kind(id) {
            ExpressionKind::If { condition, .. } | ExpressionKind::While { condition, .. }
                if *condition == target =>
            {
                return logical();
            }
            ExpressionKind::Unary {
                operator: UnaryOperator::Not,
                operand,
            } if *operand == target => return logical(),
            ExpressionKind::Binary {
                operator: BinaryOperator::And2 | BinaryOperator::Or2,
                lhs,
                rhs,
                ..
            } if *lhs == target || *rhs == target => return logical(),
            ExpressionKind::Call { callee, arguments } => {
                let arguments = &hir[arguments];
                let Some(index) = arguments
                    .iter()
                    .position(|argument| argument.value == Some(target))
                else {
                    continue;
                };
                // The declared schemes, not the call's instance: the instance already took its
                // parameter types from the argument being typed. Every overload counts, since the
                // argument picks the overload only once it is written.
                let naming = item_naming(db, position.item).as_ref()?;
                if !naming.non_locals.contains_key(callee) {
                    return None;
                }
                let name = callee_name(hir, *callee)?;
                let schemes = match declaring_item(db, ProjectFiles::try_get(db)?, &name) {
                    Some(item) => vec![global_scheme(db, item)],
                    None => stubs(db)?.schemes.get(name.as_str())?.to_vec(),
                };
                let names: Vec<Option<Symbol>> = arguments
                    .iter()
                    .map(|argument| hir.argument_name(argument))
                    .collect();
                let shapes: Vec<ArgumentShape> = names
                    .iter()
                    .map(|name| ArgumentShape {
                        name: name.as_deref(),
                        forwards_dots: false,
                    })
                    .collect();
                let arena = Bump::new();
                let mut expected = Vec::with_capacity(schemes.len());
                for scheme in &schemes {
                    let TyKind::Function(function) = scheme.body.kind(db) else {
                        return None;
                    };
                    // An inferred parameter type says how the body uses the value, not what
                    // callers pass.
                    if function.inferred {
                        return None;
                    }
                    let parameter =
                        match argument_targets(db, &arena, function, &shapes).get(index)? {
                            Some(ArgumentTarget::Positional(slot)) => {
                                function.positional.get(*slot).copied()
                            }
                            Some(ArgumentTarget::Named(slot)) => {
                                function.named.get(*slot).map(|parameter| parameter.ty)
                            }
                            Some(ArgumentTarget::Rest) => {
                                function.variadic.as_ref().map(|rest| rest.element)
                            }
                            _ => None,
                        };
                    expected.push(parameter?);
                }
                return match expected.as_slice() {
                    [single] => Some(*single),
                    _ => Some(union_of(db, expected)),
                };
            }
            _ => {}
        }
    }
    None
}

/// Whether `actual` is known not to fit `expected`, compared by kind of value only: a logical,
/// integer, double, character, complex or raw vector, a list, a function, a table, ry's native
/// values, or a named type. R widens logical to integer to double to complex, and an expected
/// logical accepts any integer or double (R reads a number as a condition or a flag), so those
/// fit. Anything the comparison cannot see through, such as a type variable or a named type
/// against a different kind, is not a mismatch.
fn type_mismatch<'db>(db: &'db dyn Db, actual: Ty<'db>, expected: Ty<'db>) -> bool {
    let (mut actual_shapes, mut expected_shapes) = (Vec::new(), Vec::new());
    if !value_shapes(db, actual, &mut actual_shapes)
        || !value_shapes(db, expected, &mut expected_shapes)
    {
        return false;
    }
    let fits = |actual: ValueShape, expected: ValueShape| match (actual, expected) {
        (ValueShape::Atomic(actual), ValueShape::Atomic(expected)) => {
            actual == expected
                || matches!(
                    (actual, expected),
                    (
                        Atomic::Logical,
                        Atomic::Integer | Atomic::Double | Atomic::Complex
                    ) | (
                        Atomic::Integer,
                        Atomic::Double | Atomic::Complex | Atomic::Logical
                    ) | (Atomic::Double, Atomic::Complex | Atomic::Logical)
                )
        }
        (ValueShape::Frame, ValueShape::List) => true,
        (actual, expected) => actual == expected,
    };
    let fits_one = actual_shapes.iter().any(|&actual| {
        expected_shapes
            .iter()
            .any(|&expected| fits(actual, expected))
    });
    !fits_one
        && !actual_shapes
            .iter()
            .chain(&expected_shapes)
            .any(|shape| matches!(shape, ValueShape::Named(_) | ValueShape::Null))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValueShape<'db> {
    Atomic(Atomic),
    List,
    Function,
    Null,
    Frame,
    Native,
    Named(Name<'db>),
}

/// Pushes the kinds of value `ty` may be, and returns false when one of them is not known.
fn value_shapes<'db>(db: &'db dyn Db, ty: Ty<'db>, shapes: &mut Vec<ValueShape<'db>>) -> bool {
    let shape = match ty.kind(db) {
        TyKind::Scalar(atomic) => ValueShape::Atomic(*atomic),
        TyKind::Vector(element) | TyKind::NamedVector(element) => match element.kind(db) {
            TyKind::Scalar(atomic) => ValueShape::Atomic(*atomic),
            _ => return false,
        },
        TyKind::List(_)
        | TyKind::NamedList(_)
        | TyKind::Tuple(_)
        | TyKind::Record(_)
        | TyKind::OpenRecord(_) => ValueShape::List,
        TyKind::NativeTuple(_)
        | TyKind::NativeRecord(_, _)
        | TyKind::Tag(..)
        | TyKind::OtherTags
        | TyKind::Native(_) => ValueShape::Native,
        TyKind::Frame(..) => ValueShape::Frame,
        TyKind::Function(_) => ValueShape::Function,
        TyKind::Null => ValueShape::Null,
        TyKind::Named(name, _) => ValueShape::Named(*name),
        TyKind::Union(members) => {
            return members
                .iter()
                .all(|member| value_shapes(db, *member, shapes));
        }
        TyKind::Any
        | TyKind::Unknown
        | TyKind::Var(_)
        | TyKind::Rigid(_)
        | TyKind::Family(..)
        | TyKind::Compared(..)
        | TyKind::Environment(_) => return false,
    };
    shapes.push(shape);
    true
}

/// How often a name is spelled, for ranking: across the project, in the current file, and in
/// the top-level item around the cursor. Nearer uses weigh more, since code tends to reuse the
/// names it has just used.
struct Usage<'db> {
    project: Vec<&'db NameUses>,
    /// The project's uses that count for calls: outside `tests/`, test files are left out,
    /// because testthat's `expect_*` are called in every test and never in package code. Test
    /// files still count for spellings, which also rank `pkg::` members, where tests show which
    /// of a package's functions the project uses.
    calls: Vec<&'db NameUses>,
    file: Option<&'db SpelledNames>,
    item: HashMap<String, u32>,
}

impl<'db> Usage<'db> {
    fn of(db: &'db dyn Db, files: ProjectFiles, file: SourceFile, offset: TextSize) -> Self {
        let mut item: HashMap<String, u32> = HashMap::new();
        if let Some(position) = typing_position(db, file, offset)
            && let Some(node) = item_node(db, position.item)
        {
            for token in node
                .descendants_with_tokens()
                .filter_map(SyntaxElement::into_token)
                .filter(|token| token.kind() == IDENT)
            {
                let name = token.text().trim_matches('`');
                match item.get_mut(name) {
                    Some(count) => *count += 1,
                    None => {
                        item.insert(name.to_owned(), 1);
                    }
                }
            }
        }
        let chunks = files.files(db).len().div_ceil(USE_CHUNK_FILES);
        Usage {
            project: (0..chunks)
                .map(|chunk| chunk_uses(db, files, chunk, true))
                .collect(),
            calls: (0..chunks)
                .map(|chunk| chunk_uses(db, files, chunk, is_test_kind(*file.kind(db))))
                .collect(),
            file: Some(spelled_names(db, file)),
            item,
        }
    }

    fn none() -> Usage<'static> {
        Usage {
            project: Vec::new(),
            calls: Vec::new(),
            file: None,
            item: HashMap::new(),
        }
    }

    fn project_count(&self, name: &str) -> u32 {
        self.project
            .iter()
            .filter_map(|uses| uses.spelled.get(name))
            .sum()
    }

    /// Calls weigh like [`Usage::count`]'s spellings: the project, then the file, three times.
    fn call_count(&self, name: &str) -> u32 {
        let project: u32 = self
            .calls
            .iter()
            .filter_map(|uses| uses.called.get(name))
            .sum();
        let file = self
            .file
            .and_then(|spelled| {
                spelled
                    .calls
                    .binary_search_by(|(called, _)| called.as_str().cmp(name))
                    .ok()
                    .and_then(|index| spelled.calls.get(index))
                    .map(|(_, count)| *count)
            })
            .unwrap_or(0);
        project.saturating_add(file.saturating_mul(FILE_USE_WEIGHT))
    }

    fn count(&self, name: &str) -> u32 {
        let file = self
            .file
            .and_then(|spelled| {
                spelled
                    .uses
                    .binary_search_by(|(spelled, _)| spelled.as_str().cmp(name))
                    .ok()
                    .and_then(|index| spelled.uses.get(index))
                    .map(|(_, count)| *count)
            })
            .unwrap_or(0);
        let item = self.item.get(name).copied().unwrap_or(0);
        self.project_count(name)
            .saturating_add(file.saturating_mul(FILE_USE_WEIGHT))
            .saturating_add(item.saturating_mul(ITEM_USE_WEIGHT))
    }
}

fn is_test_kind(kind: DocumentKind) -> bool {
    matches!(kind, DocumentKind::Test | DocumentKind::TestHelper)
}

const FILE_USE_WEIGHT: u32 = 3;
const ITEM_USE_WEIGHT: u32 = 10;

/// Offers `name = ` for each parameter of the enclosing call that no argument has claimed yet,
/// following R's matching: named arguments claim their parameter, and positional ones fill the
/// open parameters before `...` in order.
fn argument_name_completions(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    query: &str,
    installed: &mut dyn Installed,
) -> Vec<CompletionItem> {
    let Some(position) = typing_position(db, file, offset) else {
        return Vec::new();
    };
    let (Some(hir), Some(check)) = (
        item_hir(db, position.item).as_ref(),
        item_check(db, position.item),
    ) else {
        return Vec::new();
    };
    // `f(y = |)`: the cursor is the value of a named argument, which HIR leaves without a range.
    let before = file
        .text(db)
        .get(..usize::from(offset))
        .unwrap_or_default()
        .trim_end_matches(|character: char| character.is_alphanumeric() || "._".contains(character))
        .trim_end();
    if before.ends_with('=') {
        return Vec::new();
    }
    let relative = position.relative;
    let call = hir
        .expressions()
        .filter_map(|expression| match *expression.kind {
            ExpressionKind::Call { callee, arguments }
                if hir.range(callee).end() < relative && relative < expression.range.end() =>
            {
                Some((expression.range.len(), callee, arguments))
            }
            _ => None,
        })
        .min_by_key(|(length, _, _)| *length);
    let Some((_, callee, arguments)) = call else {
        return Vec::new();
    };
    let arguments = &hir[arguments];
    // The cursor is either on a bare name it is typing as a positional argument, or between
    // arguments; anywhere inside an argument's own expression or name, a name would not fit.
    let mut typed = None;
    // On the name of a named argument, the user is replacing that name, which keeps its `=`.
    let mut renaming = None;
    for (index, argument) in arguments.iter().enumerate() {
        if hir
            .argument_name_range(argument)
            .is_some_and(|range| range.contains_inclusive(relative))
        {
            renaming = Some(index);
            continue;
        }
        let Some(value) = argument.value else {
            continue;
        };
        let expression = hir.expression(value);
        if expression.range.contains_inclusive(relative) {
            if argument.name.is_some() || !matches!(expression.kind, ExpressionKind::NameRef(_)) {
                return Vec::new();
            }
            typed = Some(index);
        }
    }
    // Each parameter that can be named, with its detail, and how many come before `...` (the
    // ones a positional argument fills).
    let typed_function = check
        .editor()
        .expression_types
        .get(&callee)
        .copied()
        .filter(|ty| matches!(ty.kind(db), TyKind::Function(_)))
        .or_else(|| {
            // A call the checker types specially still has the one signature its stub declares.
            let name = callee_name(hir, callee)?;
            match stubs(db)?.schemes.get(name.as_str())?.as_slice() {
                [scheme] => Some(scheme.body),
                _ => None,
            }
        })
        .and_then(|ty| match ty.kind(db) {
            TyKind::Function(function) => Some(function),
            _ => None,
        });
    let (parameters, positional_slots): (Vec<(String, Option<String>)>, usize) =
        match typed_function {
            Some(function) => (
                function
                    .named
                    .iter()
                    .map(|field| {
                        (
                            field.name.text(db).to_owned(),
                            Some(TypeRenderer::default().render(db, field.ty)),
                        )
                    })
                    .collect(),
                function
                    .variadic
                    .as_ref()
                    .map_or(function.named.len(), |rest| rest.preceding_named),
            ),
            None => {
                let Some(formals) = untyped_formals(db, position.item, callee, installed) else {
                    return Vec::new();
                };
                let positional_slots = formals
                    .iter()
                    .position(|formal| formal.name == "...")
                    .unwrap_or(formals.len());
                (
                    formals
                        .into_iter()
                        .filter(|formal| formal.name != "...")
                        .map(|formal| {
                            let detail = formal
                                .default
                                .map(|default| format!("= {}", one_line_default(&default)));
                            (formal.name, detail)
                        })
                        .collect(),
                    positional_slots,
                )
            }
        };
    let has_dots = positional_slots < parameters.len();
    let mut formal_names: Vec<&str> = Vec::with_capacity(parameters.len() + usize::from(has_dots));
    formal_names.extend(
        parameters[..positional_slots]
            .iter()
            .map(|(name, _)| name.as_str()),
    );
    if has_dots {
        formal_names.push("...");
        formal_names.extend(
            parameters[positional_slots..]
                .iter()
                .map(|(name, _)| name.as_str()),
        );
    }
    let supplied: Vec<Option<Symbol>> = arguments
        .iter()
        .enumerate()
        .filter_map(|(index, argument)| {
            if let Some(name) = hir.argument_name(argument) {
                (renaming != Some(index)).then_some(Some(name))
            } else {
                (argument.value.is_some() && typed != Some(index)).then_some(None)
            }
        })
        .collect();
    let matched = semantics::match_r_arguments(
        &formal_names,
        supplied.iter().map(|name| name.map(Symbol::as_str)),
        semantics::MatchMode::Partial,
    );
    parameters
        .into_iter()
        .enumerate()
        .filter(|(index, (name, _))| {
            let slot = if has_dots && *index >= positional_slots {
                index + 1
            } else {
                *index
            };
            matched.formals[slot].is_none() && search_match(name, query).is_some()
        })
        .map(|(_, (name, detail))| {
            CompletionItem::new(
                match renaming {
                    Some(_) => written_name(&name).into_owned(),
                    None => format!("{} = ", written_name(&name)),
                },
                CompletionKind::Variable,
                CompletionSource::Argument,
            )
            .with_detail(detail)
        })
        .collect()
}

fn scheme_completion(db: &dyn Db, label: String, scheme: &TypeScheme<'_>) -> CompletionItem {
    let kind = match scheme.body.kind(db) {
        TyKind::Function(_) => CompletionKind::Function,
        _ => CompletionKind::Variable,
    };
    CompletionItem {
        detail: Some(TypeRenderer::default().render_scheme(db, scheme)),
        takes_arguments: scheme_takes_arguments(db, scheme),
        ..CompletionItem::new(label, kind, CompletionSource::Stdlib)
    }
}

fn scheme_takes_arguments(db: &dyn Db, scheme: &TypeScheme<'_>) -> Option<bool> {
    match scheme.body.kind(db) {
        TyKind::Function(function) => Some(
            !function.positional.is_empty()
                || !function.named.is_empty()
                || function.variadic.is_some(),
        ),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct MatchScore {
    tier: MatchTier,
    first_match_index: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum MatchTier {
    Exact,
    Prefix,
    PrefixOtherCase,
    Substring,
    Subsequence,
}

/// Shorter queries match by prefix only, so one- or two-character inputs do not surface
/// scattered matches.
const MIN_SUBSEQUENCE_QUERY_LEN: usize = 3;

/// Smart case: case-insensitive unless the query has an uppercase character. An empty query
/// matches everything.
pub fn search_match(candidate: &str, query: &str) -> Option<MatchScore> {
    let case_sensitive = query_is_case_sensitive(query);
    // Most candidates are settled here, before the character scan below.
    if prefix_under_case(candidate, query, case_sensitive) {
        // Smart case still prefers the spelling the user typed: `re` is `return` before `Re`.
        let tier = if candidate == query {
            MatchTier::Exact
        } else if candidate.starts_with(query) {
            MatchTier::Prefix
        } else {
            MatchTier::PrefixOtherCase
        };
        return Some(MatchScore {
            tier,
            first_match_index: 0,
        });
    }
    if query.chars().count() < MIN_SUBSEQUENCE_QUERY_LEN {
        return None;
    }

    let equal = |left: char, right: char| {
        if case_sensitive {
            left == right
        } else if left.is_ascii() && right.is_ascii() {
            left.eq_ignore_ascii_case(&right)
        } else {
            left.to_lowercase().eq(right.to_lowercase())
        }
    };
    let mut query_chars = query.chars().peekable();
    let mut first_match_index = None;
    for (index, candidate_char) in candidate.chars().enumerate() {
        let Some(&query_char) = query_chars.peek() else {
            break;
        };
        if equal(candidate_char, query_char) {
            if first_match_index.is_none() {
                first_match_index = Some(index as u32);
            }
            query_chars.next();
        }
    }
    if query_chars.peek().is_some() {
        return None;
    }
    let tier = if substring_under_case(candidate, query, case_sensitive) {
        MatchTier::Substring
    } else {
        MatchTier::Subsequence
    };
    Some(MatchScore {
        tier,
        first_match_index: first_match_index.unwrap_or(0),
    })
}

fn query_is_case_sensitive(query: &str) -> bool {
    query.chars().any(|character| character.is_uppercase())
}

fn prefix_under_case(candidate: &str, query: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        candidate.starts_with(query)
    } else {
        let mut candidate = candidate.chars().flat_map(char::to_lowercase);
        query
            .chars()
            .flat_map(char::to_lowercase)
            .all(|character| candidate.next() == Some(character))
    }
}

fn substring_under_case(candidate: &str, query: &str, case_sensitive: bool) -> bool {
    if case_sensitive {
        candidate.contains(query)
    } else if candidate.is_ascii() && query.is_ascii() {
        query.is_empty()
            || candidate
                .as_bytes()
                .windows(query.len())
                .any(|window| window.eq_ignore_ascii_case(query.as_bytes()))
    } else {
        candidate.to_lowercase().contains(&query.to_lowercase())
    }
}

/// `...` renders at its formal position, so span indexes line up with `active_parameter`'s
/// display translation.
fn render_signature<'db>(
    db: &'db dyn Db,
    renderer: &mut TypeRenderer<'db>,
    prefix: String,
    function: &FunctionType<'db>,
) -> (String, Vec<TextRange>) {
    let mut parts: Vec<String> = Vec::new();
    for ty in function.positional {
        parts.push(renderer.render(db, *ty));
    }
    for field in function.named {
        let mut name = written_name(field.name.text(db));
        if field.optional {
            name = format!("[{name}]").into();
        }
        parts.push(format!("{name}: {}", renderer.render(db, field.ty)));
    }
    if let Some(rest) = &function.variadic {
        let at = function.positional.len() + rest.preceding_named.min(function.named.len());
        parts.insert(at, format!("...: {}", renderer.render(db, rest.element)));
    }

    let mut label = prefix;
    label.push_str("fn(");
    let mut parameters = Vec::new();
    for (index, part) in parts.iter().enumerate() {
        if index > 0 {
            label.push_str(", ");
        }
        let start = TextSize::from(label.len() as u32);
        label.push_str(part);
        parameters.push(TextRange::new(start, TextSize::from(label.len() as u32)));
    }
    label.push_str(") -> ");
    label.push_str(&renderer.render(db, function.ret));
    (label, parameters)
}

/// Matching works in slot space (positionals, named, rest last) and translates to display order,
/// which interleaves `...` at its formal position.
fn active_parameter(
    db: &dyn Db,
    function: &FunctionType<'_>,
    rendered_count: usize,
    arguments: &[Argument],
    hir: &Module,
    cursor_index: usize,
) -> Option<usize> {
    if rendered_count == 0 {
        return None;
    }
    let preceding_named = function
        .variadic
        .as_ref()
        .map_or(function.named.len(), |variadic| {
            variadic.preceding_named.min(function.named.len())
        });
    let mut formal_names: Vec<&str> = Vec::with_capacity(
        function.positional.len() + function.named.len() + usize::from(function.variadic.is_some()),
    );
    formal_names.resize(function.positional.len(), "");
    formal_names.extend(
        function.named[..preceding_named]
            .iter()
            .map(|field| field.name.text(db)),
    );
    if function.variadic.is_some() {
        formal_names.push("...");
    }
    formal_names.extend(
        function.named[preceding_named..]
            .iter()
            .map(|field| field.name.text(db)),
    );
    active_parameter_for_formals(&formal_names, arguments, hir, cursor_index)
        .map(|slot| slot.min(rendered_count - 1))
}

/// Variables are presentable only under a top-level function type, whose label generalizes them
/// into binders; anywhere else they would render as unanchored type parameters.
fn inferred_scheme<'db>(
    db: &'db dyn Db,
    check: &ItemCheck<'db>,
    id: ExprId,
    value: ExprId,
    is_root: bool,
) -> Option<TypeScheme<'db>> {
    let mut scheme = if is_root {
        check.scheme.clone()?
    } else {
        let ty = check
            .editor()
            .expression_types
            .get(&id)
            .or_else(|| check.editor().expression_types.get(&value))?;
        TypeScheme::monomorphic(*ty)
    };
    scheme.body = without_impossible_vectors(db, scheme.body);
    // Inside a function, a variable the signature binds reads as the signature's `T`; one it
    // does not bind has no name the reader can find.
    let variables_allowed = matches!(scheme.body.kind(db), TyKind::Function(_))
        || (!is_root && !contains_inference_var(db, scheme.body));
    is_hintable(db, scheme.body, variables_allowed).then_some(scheme)
}

/// Drops the union members that name an atomic vector of non-atomic elements, such as the
/// `Position[]` in `list[Position] | Position[]` that instantiating `vapply`'s `list[T] | T[]`
/// with a record leaves behind. No value has that type, so the hint reads shorter and means
/// the same.
fn without_impossible_vectors<'db>(db: &'db dyn Db, ty: Ty<'db>) -> Ty<'db> {
    match ty.kind(db) {
        TyKind::Union(members) => {
            let kept: Vec<Ty<'db>> = members
                .iter()
                .filter(|member| !is_impossible_vector(db, **member))
                .map(|&member| without_impossible_vectors(db, member))
                .collect();
            match kept.as_slice() {
                [] => ty,
                [single] => *single,
                _ => Ty::new(db, TyKind::Union(&kept)),
            }
        }
        TyKind::Function(function) => {
            let positional: Vec<Ty<'db>> = function
                .positional
                .iter()
                .map(|&positional| without_impossible_vectors(db, positional))
                .collect();
            let named: Vec<Parameter<'db>> = function
                .named
                .iter()
                .map(|parameter| Parameter {
                    ty: without_impossible_vectors(db, parameter.ty),
                    ..*parameter
                })
                .collect();
            Ty::new(
                db,
                TyKind::Function(&FunctionType {
                    positional: &positional,
                    named: &named,
                    ret: without_impossible_vectors(db, function.ret),
                    ..**function
                }),
            )
        }
        _ => ty,
    }
}

fn is_impossible_vector(db: &dyn Db, ty: Ty<'_>) -> bool {
    let (TyKind::Vector(element) | TyKind::NamedVector(element)) = ty.kind(db) else {
        return false;
    };
    let is_structured = |ty: Ty<'_>| {
        matches!(
            ty.kind(db),
            TyKind::NativeRecord(_, _)
                | TyKind::NativeTuple(_)
                | TyKind::Tag(..)
                | TyKind::Record(_)
                | TyKind::Tuple(_)
                | TyKind::List(_)
                | TyKind::NamedList(_)
                | TyKind::Frame(..)
                | TyKind::Function(_)
        )
    };
    match element.kind(db) {
        // A nominal is impossible as an element only when its representation is.
        TyKind::Named(name, _) => ProjectFiles::try_get(db).is_some_and(|files| {
            project_type_definitions(db, files)
                .get(name)
                .is_some_and(|definition| is_structured(definition.body))
        }),
        _ => is_structured(*element),
    }
}

fn is_hintable(db: &dyn Db, ty: Ty<'_>, variables_allowed: bool) -> bool {
    match ty.kind(db) {
        TyKind::Unknown => false,
        TyKind::Var(_) | TyKind::Rigid(_) | TyKind::Family(..) | TyKind::Compared(..) => {
            variables_allowed
        }
        TyKind::Any | TyKind::Null | TyKind::Scalar(_) | TyKind::OtherTags | TyKind::Native(_) => {
            true
        }
        TyKind::NativeTuple(items) => items
            .iter()
            .all(|&item| is_hintable(db, item, variables_allowed)),
        TyKind::NativeRecord(fields, _) => fields
            .iter()
            .all(|field| is_hintable(db, field.ty, variables_allowed)),
        TyKind::Tag(_, payload) => {
            payload.is_none_or(|payload| is_hintable(db, payload, variables_allowed))
        }
        TyKind::Vector(element)
        | TyKind::NamedVector(element)
        | TyKind::List(element)
        | TyKind::NamedList(element) => is_hintable(db, *element, variables_allowed),
        TyKind::Tuple(items) => items
            .iter()
            .all(|&item| is_hintable(db, item, variables_allowed)),
        TyKind::Record(fields)
        | TyKind::OpenRecord(fields)
        | TyKind::Environment(fields)
        | TyKind::Frame(_, Some(fields), _) => fields
            .iter()
            .all(|field| is_hintable(db, field.ty, variables_allowed)),
        TyKind::Frame(_, None, _) => true,
        TyKind::Union(members) => members
            .iter()
            .all(|&member| is_hintable(db, member, variables_allowed)),
        TyKind::Named(_, arguments) => arguments
            .iter()
            .all(|&argument| is_hintable(db, argument, variables_allowed)),
        TyKind::Function(function) => {
            function
                .positional
                .iter()
                .all(|&ty| is_hintable(db, ty, variables_allowed))
                && function
                    .named
                    .iter()
                    .all(|field| is_hintable(db, field.ty, variables_allowed))
                && function
                    .variadic
                    .as_ref()
                    .is_none_or(|rest| is_hintable(db, rest.element, variables_allowed))
                && is_hintable(db, function.ret, variables_allowed)
        }
    }
}

/// `StubGlobal` names are declared only by the stubs: navigable, but references stay empty and
/// rename refuses.
enum Target<'db> {
    Slot {
        item: Item<'db>,
        binding: BindingId,
    },
    /// A `<T>` binder's occurrences, which never leave the function or definition binding it.
    TypeParameter(Vec<Occurrence>),
    Tag(String),
    Global(String),
    TypeName(String),
    StubGlobal(String),
    /// Declared by neither the project nor the stubs: navigable through the host's library,
    /// with no references or rename.
    Package(PackageTarget),
    Field(fields::FieldTarget),
    S4 {
        name: String,
        kind: S4Kind,
    },
}

fn target_at<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<Target<'db>> {
    through_copies(db, files, written_target_at(db, files, file, offset)?)
}

/// A replacement assignment's local copy stands for the variable it was copied from.
fn through_copies<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    target: Target<'db>,
) -> Option<Target<'db>> {
    let Target::Slot { item, binding } = target else {
        return Some(target);
    };
    let naming = item_naming(db, item).as_ref()?;
    Some(match copy_origin(naming, binding) {
        CopySource::Slot(origin) => match naming.bindings.get(&origin) {
            Some(info) if binds_global(naming, origin, info) => {
                Target::Global(info.name.to_string())
            }
            _ => Target::Slot {
                item,
                binding: origin,
            },
        },
        CopySource::NonLocal(name) => non_local_target(db, files, &name),
    })
}

/// The variable a replacement assignment's local copy was copied from, through any chain of
/// copies (`naming::ItemNaming::replacement_copies`), or the binding itself when it is no copy.
fn copy_origin(naming: &ItemNaming, mut binding: BindingId) -> CopySource {
    // Naming records a copy's source from a strictly enclosing scope, so a chain is no longer
    // than the scope nesting; the bound only keeps a malformed map from hanging the editor.
    for _ in 0..naming.extras().replacement_copies.len() {
        let Some(source) = naming.extras().replacement_copies.get(&binding) else {
            break;
        };
        match *source {
            CopySource::Slot(outer) => binding = outer,
            CopySource::NonLocal(name) => return CopySource::NonLocal(name),
        }
    }
    CopySource::Slot(binding)
}

fn written_target_at<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    file: SourceFile,
    offset: TextSize,
) -> Option<Target<'db>> {
    if let Some(cursor) = type_parameter_at(db, file, offset) {
        return Some(Target::TypeParameter(type_parameter_occurrences(
            file, &cursor,
        )));
    }
    if let Some((name, _)) = tag_at(db, file, offset) {
        return Some(Target::Tag(name));
    }
    if let Some(cursor) = annotation_type_at(db, file, offset) {
        let declared = cursor.navigable
            && (type_name_occurrences(db, files, &cursor.name)
                .iter()
                .any(|occurrence| occurrence.is_declaration)
                || stubs(db).is_some_and(|library| library.nominals.contains(&cursor.name)));
        return declared.then_some(Target::TypeName(cursor.name));
    }

    let position = position_in_item(db, file, offset)?;
    let naming = item_naming(db, position.item).as_ref()?;

    if let Some(field) = fields::field_at(db, files, position.item, position.relative) {
        return Some(Target::Field(field));
    }
    if let Some(hir) = item_hir(db, position.item)
        && let Some(argument) = named_argument_at(hir, position.relative)
    {
        // An argument name that binds a variable, such as the iterator `g` in
        // `foreach(g = groups)`, declares that variable rather than naming a parameter.
        let declared = naming
            .bindings
            .iter()
            .find(|(_, info)| info.range == argument.range && info.name == argument.name);
        return match declared {
            Some((binding, info)) if binds_global(naming, *binding, info) => {
                Some(Target::Global(info.name.to_string()))
            }
            Some((binding, _)) => Some(Target::Slot {
                item: position.item,
                binding: *binding,
            }),
            None => parameter_target(db, files, position.item, &argument),
        };
    }
    if let Some(expression) = position.expression_at()
        && let Some(target) = expression_target(db, files, position.item, naming, expression)
    {
        return Some(target);
    }

    // A generic the project defines is also an ordinary global function (`setGeneric` binds its
    // name), so its strings and its calls are one symbol.
    if let Some(occurrence) = s4_occurrences_in(db, file)
        .into_iter()
        .find(|occurrence| occurrence.range.contains_inclusive(offset))
    {
        if occurrence.kind == S4Kind::Generic
            && global_declaration_exists(db, files, &occurrence.name)
        {
            return Some(Target::Global(occurrence.name));
        }
        return Some(Target::S4 {
            name: occurrence.name,
            kind: occurrence.kind,
        });
    }

    // Parameters and loop variables have no expression, and where siblings abut, the expression
    // ending at the cursor outranks the declaration starting there; finding the declaration here
    // keeps goto-definition reciprocal with references. Smallest range first for determinism.
    let (binding, info) = naming
        .bindings
        .iter()
        .filter(|(_, info)| {
            info.range.contains(position.relative)
                || info.range.end() == position.relative && !name_starts_at(db, file, offset)
        })
        .min_by_key(|(binding, info)| (info.range.len(), binding.0))?;
    if binds_global(naming, *binding, info) {
        return Some(Target::Global(info.name.to_string()));
    }
    Some(Target::Slot {
        item: position.item,
        binding: *binding,
    })
}

/// The signature-help label of the parameter a named argument at `offset` fills.
fn filled_parameter(
    db: &dyn Db,
    file: SourceFile,
    offset: TextSize,
    name: Symbol,
) -> Option<String> {
    let help = signature_help(db, file, offset)?;
    let signature = help.signatures.get(help.active_signature)?;
    let span = signature.parameters.get(signature.active_parameter?)?;
    let label = signature.label.get(std::ops::Range::<usize>::from(*span))?;
    let spelled = label.trim_start_matches('[').split([']', ':']).next()?;
    (spelled == name.as_str()).then(|| label.to_owned())
}

/// Where a name read navigates, or `None` when it reaches nothing the project or a stub declares.
fn expression_target<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    item: Item<'db>,
    naming: &ItemNaming,
    expression: ExprId,
) -> Option<Target<'db>> {
    if let ExpressionKind::Namespace {
        package: Some(package),
        name: Some(name),
        ..
    } = item_hir(db, item).as_ref()?.kind(expression)
    {
        if is_own_package(db, package.as_str()) {
            return global_declaration_exists(db, files, name.as_str())
                .then(|| Target::Global(name.to_string()));
        }
        // A stub declares names by their bare spelling, so the qualifier must name the package
        // that declaration belongs to. Any other qualified name is the package's to define.
        if declaring_namespace(db, name.as_str()) == Some(package.as_str())
            && stub_declaration(db, name.as_str()).is_some()
        {
            return Some(Target::StubGlobal(name.to_string()));
        }
        return Some(Target::Package(PackageTarget {
            packages: vec![package.to_string()],
            name: name.to_string(),
        }));
    }
    // A call head skips bindings that hold no function, so it navigates where the call goes.
    let callee_target = item_check(db, item)
        .and_then(|check| check.editor().callee_targets.get(&expression).copied());
    let binding = match callee_target {
        Some(CalleeTarget::Slot(binding)) => Some(binding),
        Some(CalleeTarget::Project | CalleeTarget::Library) => {
            let ExpressionKind::NameRef(name) = &item_hir(db, item).as_ref()?.kind(expression)
            else {
                return None;
            };
            // The checker's global scope holds the library's functions too.
            return Some(match callee_target {
                Some(CalleeTarget::Project) => non_local_target(db, files, name.as_str()),
                _ => Target::StubGlobal(name.to_string()),
            });
        }
        None => naming.resolutions.get(&expression).copied(),
    };
    if let Some(binding) = &binding {
        let info = naming.bindings.get(binding)?;
        // Cross-item reads resolve to the name, so the item's own top-level binding is the
        // global.
        if binds_global(naming, *binding, info) {
            return Some(Target::Global(info.name.to_string()));
        }
        return Some(Target::Slot {
            item,
            binding: *binding,
        });
    }
    // A quiet read (data masking, an opaque operator) navigates like any cross-item read;
    // only its diagnostic is withheld.
    if let Some(name) = naming
        .non_locals
        .get(&expression)
        .or_else(|| naming.quiet_reads.get(&expression))
    {
        // A bare name a frame query reads as a column is no read of the global of that name.
        let hir = item_hir(db, item).as_ref()?;
        if frame_column_reads(db, item, hir, naming).contains(&hir.range(expression)) {
            return None;
        }
        return Some(non_local_target(db, files, name));
    }
    None
}

/// Whether a binding of an item is the project's global of that name: a top-level assignment, or
/// the variable of a top-level loop, which later statements read like one.
fn binds_global(naming: &ItemNaming, binding: BindingId, info: &BindingInfo) -> bool {
    info.kind == BindingKind::TopLevel || naming.extras().loop_bound_slots.contains(&binding)
}

/// Where a name the item does not bind navigates: the project's global, a stub's declaration,
/// or the packages that may export it.
fn non_local_target<'db>(db: &'db dyn Db, files: ProjectFiles, name: &str) -> Target<'db> {
    if global_declaration_exists(db, files, name) {
        return Target::Global(name.to_string());
    }
    if stub_declaration(db, name).is_some() && !hidden_by_prelude(db, name) {
        return Target::StubGlobal(name.to_string());
    }
    Target::Package(PackageTarget {
        packages: candidate_packages(db, name),
        name: name.to_string(),
    })
}

/// A named argument in a call, `name` in `f(name = value)`.
struct NamedArgument {
    callee: ExprId,
    name: Symbol,
    value: Option<ExprId>,
    /// Relative to the item.
    range: TextRange,
}

fn named_argument_at(hir: &Module, relative: TextSize) -> Option<NamedArgument> {
    hir.expressions().find_map(|expression| {
        let ExpressionKind::Call { callee, arguments } = expression.kind else {
            return None;
        };
        if !expression.range.contains_inclusive(relative) {
            return None;
        }
        hir[arguments].iter().find_map(|argument| {
            let range = hir.argument_name_range(argument)?;
            range.contains_inclusive(relative).then_some(())?;
            Some(NamedArgument {
                callee: *callee,
                name: hir.argument_name(argument)?,
                value: argument.value,
                range,
            })
        })
    })
}

/// The parameter a named argument fills: a project function's parameter slot, or the library
/// function itself when a stub or an installed package declares the callee, since a library
/// parameter has no site of its own.
/// R's partial matching (`f(fac = 1)` for `factor`) is not followed.
fn parameter_target<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    item: Item<'db>,
    argument: &NamedArgument,
) -> Option<Target<'db>> {
    let naming = item_naming(db, item).as_ref()?;
    let hir = item_hir(db, item).as_ref()?;
    let callee = match hir.kind(argument.callee) {
        ExpressionKind::Field { .. } => {
            Target::Field(fields::resolve_field(db, files, item, argument.callee))
        }
        _ => expression_target(db, files, item, naming, argument.callee)?,
    };
    match callee {
        Target::Global(_) | Target::Slot { .. } => {
            let (item, function) = bound_function(db, files, &callee, (item, argument.callee))?;
            function_parameter(db, item, function, argument.name)
        }
        library @ (Target::StubGlobal(_) | Target::Package(_)) => Some(library),
        // `object$method(deep = TRUE)`: the parameter of the function the field was given.
        Target::Field(field) if field.precise => field.sites.iter().find_map(|site| {
            let position = position_in_item(db, site.file, site.range.start())?;
            let hir = item_hir(db, position.item).as_ref()?;
            let declared = site.range - position.item_offset;
            let function = hir
                .expressions()
                .find_map(|expression| match &expression.kind {
                    ExpressionKind::Call { arguments, .. } => {
                        hir[arguments].iter().find_map(|named| {
                            (hir.argument_name_range(named)? == declared).then_some(named.value?)
                        })
                    }
                    ExpressionKind::Record(fields) => hir[fields]
                        .iter()
                        .find(|record_field| record_field.name_range == declared)
                        .map(|record_field| record_field.value),
                    ExpressionKind::Assign { target, value, .. } => {
                        matches!(hir.kind(*target), ExpressionKind::Field { name: Some(name), .. }
                        if hir.name_range(*name) == declared)
                        .then_some(*value)
                    }
                    _ => None,
                })?;
            function_parameter(db, position.item, function, argument.name)
        }),
        _ => None,
    }
}

/// The parameter named `name` of the function expression `function`.
fn function_parameter<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
    function: ExprId,
    name: Symbol,
) -> Option<Target<'db>> {
    let hir = item_hir(db, item).as_ref()?;
    let naming = item_naming(db, item).as_ref()?;
    let ExpressionKind::Function { parameters, .. } = hir.kind(function) else {
        return None;
    };
    let parameter = hir[parameters]
        .iter()
        .find(|parameter| parameter.name == name)?;
    let (binding, _) = naming
        .bindings
        .iter()
        .find(|(_, info)| info.kind == BindingKind::Parameter && info.range == parameter.range)?;
    Some(Target::Slot {
        item,
        binding: *binding,
    })
}

/// The function literal a call at `call` (an item and its callee) runs through `target`, with the
/// item that holds it. A global is the writer the call reaches: the nearest earlier one in the file
/// for a call at top level, and for a call inside a function the file's last one in a script or the
/// package's definition. Within the item that holds the call, the write is the last one before it,
/// or the last one at all when none precedes it (a closure defined above the write). A function a
/// top-level block assigns, as in `local({ helper <- function(...) })`, is no item of its own, so
/// its item is found from the declaration, as definition finds it.
fn bound_function<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    target: &Target<'db>,
    call: (Item<'db>, ExprId),
) -> Option<(Item<'db>, ExprId)> {
    let (calling, callee) = call;
    let (item, binding) = match target {
        Target::Slot { item, binding } => (*item, *binding),
        Target::Global(name) => {
            let item = reaching_item(db, files, calling, callee, name).or_else(|| {
                let declaration = occurrences(db, files, target)
                    .into_iter()
                    .find(|occurrence| occurrence.is_declaration)?;
                Some(position_in_item(db, declaration.file, declaration.range.start())?.item)
            })?;
            let binding = item_naming(db, item)
                .as_ref()?
                .bindings
                .iter()
                .find(|(_, info)| info.kind == BindingKind::TopLevel && &info.name == name)
                .map(|(binding, _)| *binding)?;
            (item, binding)
        }
        _ => return None,
    };
    let hir = item_hir(db, item).as_ref()?;
    let naming = item_naming(db, item).as_ref()?;
    // A call inside a closure runs later, so it reaches the last definition the closure may
    // still see, not the one written before it.
    let call_start = (item == calling).then(|| {
        naming
            .extras()
            .captured_reads
            .get(&callee)
            .copied()
            .unwrap_or_else(|| hir.range(callee).start())
    });
    let (mut before_call, mut last) = (None, None);
    for expression in hir.expressions() {
        let ExpressionKind::Assign { target, value, .. } = expression.kind else {
            continue;
        };
        if naming.resolutions.get(target) != Some(&binding)
            || !matches!(hir.kind(*value), ExpressionKind::Function { .. })
        {
            continue;
        }
        if call_start.is_some_and(|start| hir.range(*value).end() <= start) {
            before_call = Some(*value);
        }
        last = Some(*value);
    }
    Some((item, before_call.or(last)?))
}

/// Whether `expression` sits inside a function literal of its item, so a read there runs when the
/// function is called rather than where it is written.
fn inside_function(hir: &Module, expression: ExprId) -> bool {
    let range = hir.range(expression);
    hir.expressions().enumerate().any(|(index, candidate)| {
        matches!(candidate.kind, ExpressionKind::Function { .. })
            && hir.range(ExprId::new(index)).contains_range(range)
    })
}

/// The named arguments that fill a parameter at the calls of its function, so a rename of the
/// parameter keeps those calls matching it.
fn named_argument_occurrences(
    db: &dyn Db,
    files: ProjectFiles,
    item: Item<'_>,
    binding: BindingId,
    result: &mut Vec<Occurrence>,
) -> bool {
    let (Some(hir), Some(naming)) = (item_hir(db, item), item_naming(db, item)) else {
        return true;
    };
    let Some(info) = naming.bindings.get(&binding) else {
        return true;
    };
    if info.kind != BindingKind::Parameter {
        return true;
    }
    let Some(function) = hir
        .expressions()
        .enumerate()
        .find_map(|(index, expression)| {
            let ExpressionKind::Function { parameters, .. } = expression.kind else {
                return None;
            };
            hir[parameters]
                .iter()
                .any(|parameter| parameter.range == info.range)
                .then(|| ExprId::new(index))
        })
    else {
        return true;
    };
    let function_binding = hir
        .expressions()
        .find_map(|expression| match expression.kind {
            ExpressionKind::Assign { target, value, .. } if *value == function => {
                naming.resolutions.get(target).copied()
            }
            _ => None,
        });
    let mut callers = Vec::new();
    let mut renamable = true;
    match function_binding.and_then(|binding| Some((binding, naming.bindings.get(&binding)?))) {
        Some((_, function_info)) if function_info.kind == BindingKind::TopLevel => {
            callers = occurrences(db, files, &Target::Global(function_info.name.to_string()));
        }
        Some((function_binding, _)) => {
            slot_occurrences(db, item, function_binding, &mut callers);
        }
        // A method, `list(copy = function(deep) ...)`: its calls are the reads of the field.
        // A rename must reach every one of them, so a guessed field or an untraced
        // same-named read refuses it.
        None => {
            if let Some(declared) = field_holding(hir, function) {
                match fields::field_at(db, files, item, declared.start()) {
                    Some(field) if field.precise => {
                        let found = fields::field_occurrences(db, files, &field);
                        renamable = found.renamable;
                        callers = found.occurrences;
                    }
                    _ => renamable = false,
                }
            }
        }
    }
    for caller in callers.iter().filter(|caller| !caller.is_declaration) {
        let Some(position) = position_in_item(db, caller.file, caller.range.start()) else {
            continue;
        };
        let Some(caller_hir) = item_hir(db, position.item) else {
            continue;
        };
        let head = caller.range - position.item_offset;
        for expression in caller_hir.expressions() {
            let ExpressionKind::Call { callee, arguments } = expression.kind else {
                continue;
            };
            let callee_range = caller_hir.range(*callee);
            if callee_range.end() != head.end() || !callee_range.contains_range(head) {
                continue;
            }
            result.extend(caller_hir[arguments].iter().filter_map(|argument| {
                (caller_hir.argument_name(argument)? == info.name).then_some(())?;
                Some(Occurrence {
                    file: caller.file,
                    range: caller_hir.argument_name_range(argument)? + position.item_offset,
                    is_declaration: false,
                })
            }));
        }
    }
    renamable
}

/// The item-relative name range of the field that `value` is put into: a named argument of a
/// call, a record field, or a `receiver$name <- value` write.
fn field_holding(hir: &Module, value: ExprId) -> Option<TextRange> {
    hir.expressions()
        .find_map(|expression| match &expression.kind {
            ExpressionKind::Call { arguments, .. } => hir[arguments]
                .iter()
                .find(|argument| argument.value == Some(value))
                .and_then(|argument| hir.argument_name_range(argument)),
            ExpressionKind::Record(fields) => hir[fields]
                .iter()
                .find(|field| field.value == value)
                .map(|field| field.name_range),
            ExpressionKind::Assign {
                target,
                value: assigned,
                ..
            } if *assigned == value => match hir.kind(*target) {
                ExpressionKind::Field {
                    name: Some(name), ..
                } => Some(hir.name_range(*name)),
                _ => None,
            },
            _ => None,
        })
}

/// Counts conditional top-level writes too, matching the occurrence walk's notion of a
/// declaration.
fn global_declaration_exists(db: &dyn Db, files: ProjectFiles, name: &str) -> bool {
    Symbol::lookup(name).is_some_and(|name| project_global_names(db, files).contains(&name))
}

fn occurrences(db: &dyn Db, files: ProjectFiles, target: &Target<'_>) -> Vec<Occurrence> {
    let mut result = Vec::new();
    match target {
        Target::StubGlobal(_) | Target::Package(_) => {}
        Target::Field(field) => result = fields::field_occurrences(db, files, field).occurrences,
        Target::TypeParameter(occurrences) => result = occurrences.clone(),
        Target::Tag(name) => result = tag_occurrences(db, files, name),
        Target::Slot { item, binding } => {
            slot_occurrences(db, *item, *binding, &mut result);
            named_argument_occurrences(db, files, *item, *binding, &mut result);
            if let Some(naming) = item_naming(db, *item) {
                for &copy in naming.extras().replacement_copies.keys() {
                    if copy_origin(naming, copy) == CopySource::Slot(*binding) {
                        slot_occurrences(db, *item, copy, &mut result);
                    }
                }
            }
        }
        Target::TypeName(name) => result = type_name_occurrences(db, files, name),
        Target::S4 { name, kind } => {
            for &file in files.files(db) {
                if file.text(db).contains(name.as_str()) {
                    result.extend(s4_occurrences(db, file, name, *kind));
                }
            }
        }
        // An occurrence spells the name, so a text search skips nearly all of a large project
        // before any item is lowered or named.
        Target::Global(name) => {
            // A call goes past a binding that holds no function, to the library's function of
            // the name when there is one, so a call head is the global's occurrence only where
            // the checker sends it to the project. A name every item defines as a function
            // takes all of its calls, and no caller is checked to list them.
            let mut holds_value = false;
            let mut calls: Vec<(Item<'_>, ExprId, Occurrence)> = Vec::new();
            for &file in files.files(db) {
                let text = file.text(db);
                if !may_spell(text, name.as_str()) {
                    continue;
                }
                result.extend(s4_occurrences(db, file, name, S4Kind::Generic));
                for &item in item_tree(db, file) {
                    let Some(node) = item_node(db, item) else {
                        continue;
                    };
                    let spells_name = text
                        .get(std::ops::Range::<usize>::from(node.text_range()))
                        .is_some_and(|source| may_spell(source, name.as_str()));
                    if !spells_name {
                        continue;
                    }
                    // `ownpkg::name` reaches the project's own definition, so it is a use too.
                    result.extend(
                        node.descendants()
                            .filter(|namespace| namespace.kind() == NAMESPACE_EXPR)
                            .filter_map(|namespace| {
                                let mut names =
                                    namespace.children().filter(|child| child.kind() == NAME);
                                let package = names.next()?;
                                let used = names.next()?;
                                (used.text() == name.as_str() && is_own_package(db, package.text()))
                                    .then(|| Occurrence {
                                        file,
                                        range: used.text_range(),
                                        is_declaration: false,
                                    })
                            }),
                    );
                    let Some(naming) = item_naming(db, item) else {
                        continue;
                    };
                    for (binding, info) in &naming.bindings {
                        if binds_global(naming, *binding, info) && info.name == *name {
                            holds_value |= *item.kind(db) != ItemKind::Function;
                            slot_occurrences(db, item, *binding, &mut result);
                        }
                    }
                    for &copy in naming.extras().replacement_copies.keys() {
                        let copies_global = match copy_origin(naming, copy) {
                            CopySource::NonLocal(source) => source == *name,
                            CopySource::Slot(origin) => {
                                naming.bindings.get(&origin).is_some_and(|info| {
                                    binds_global(naming, origin, info) && info.name == *name
                                })
                            }
                        };
                        if copies_global {
                            slot_occurrences(db, item, copy, &mut result);
                        }
                    }
                    if let Some(hir) = item_hir(db, item) {
                        let item_offset = node.text_range().start();
                        let mut reads: Vec<ExprId> = naming
                            .non_locals
                            .iter()
                            .chain(&naming.quiet_reads)
                            .filter(|(_, non_local)| *non_local == name)
                            .map(|(expression, _)| *expression)
                            .collect();
                        reads.sort_unstable();
                        // A bare name in a frame query that names a column reads the column.
                        let columns = if reads.is_empty() {
                            Vec::new()
                        } else {
                            frame_column_reads(db, item, hir, naming)
                        };
                        let mut callees: Vec<ExprId> = hir
                            .expressions()
                            .filter_map(|expression| match &expression.kind {
                                ExpressionKind::Call { callee, .. } => Some(*callee),
                                _ => None,
                            })
                            .filter(|callee| reads.binary_search(callee).is_ok())
                            .collect();
                        callees.sort_unstable();
                        // A `<<-` that finds no binding above it creates the global, so goto
                        // definition lands on it and it declares the name.
                        let super_targets: Vec<ExprId> = hir
                            .expressions()
                            .filter_map(|expression| match &expression.kind {
                                ExpressionKind::Assign {
                                    spelling: AssignSpelling::Super,
                                    target,
                                    ..
                                } => Some(*target),
                                _ => None,
                            })
                            .collect();
                        for expression in reads {
                            if columns.contains(&hir.range(expression)) {
                                continue;
                            }
                            let occurrence = Occurrence {
                                file,
                                range: name_range(hir, expression, name) + item_offset,
                                is_declaration: super_targets.contains(&expression),
                            };
                            match callees.binary_search(&expression) {
                                Ok(_) => calls.push((item, expression, occurrence)),
                                Err(_) => result.push(occurrence),
                            }
                        }
                        // A call head bound locally to a value falls through to the global.
                        let named_here = |expression: &ExprId| {
                            naming
                                .resolutions
                                .get(expression)
                                .and_then(|binding| naming.bindings.get(binding))
                                .is_some_and(|info| info.name == *name)
                        };
                        let calls: Vec<ExprId> = naming
                            .callee_fallbacks
                            .keys()
                            .copied()
                            .filter(named_here)
                            .collect();
                        if !calls.is_empty()
                            && let Some(check) = item_check(db, item)
                        {
                            result.extend(
                                calls
                                    .into_iter()
                                    .filter(|expression| {
                                        check.editor().callee_targets.get(expression)
                                            == Some(&CalleeTarget::Project)
                                    })
                                    .map(|expression| Occurrence {
                                        file,
                                        range: name_range(hir, expression, name) + item_offset,
                                        is_declaration: false,
                                    }),
                            );
                        }
                    }
                }
            }
            result.extend(
                calls
                    .into_iter()
                    .filter(|(item, expression, _)| {
                        !holds_value
                            || item_check(db, *item).is_none_or(|check| {
                                check.editor().callee_targets.get(expression)
                                    != Some(&CalleeTarget::Library)
                            })
                    })
                    .map(|(_, _, occurrence)| occurrence),
            );
        }
    }
    let file_order: HashMap<SourceFile, usize> = files
        .files(db)
        .iter()
        .enumerate()
        .map(|(index, file)| (*file, index))
        .collect();
    result.sort_by_key(|occurrence| {
        (
            file_order.get(&occurrence.file).copied(),
            occurrence.range.start(),
        )
    });
    result.dedup_by_key(|occurrence| (occurrence.file, occurrence.range));
    // A range shifted by one byte is in bounds, and a rename through it destroys code.
    debug_assert!(
        {
            let mut names = result.iter().filter_map(|occurrence| {
                let text = occurrence.file.text(db);
                Some(spelled_variable(
                    text.get(std::ops::Range::<usize>::from(occurrence.range))?,
                ))
            });
            names
                .next()
                .is_none_or(|first| names.all(|name| name == first))
        },
        "the occurrences of one name are spelled differently: {result:?}"
    );
    result
}

/// Whether `text` can spell `name`. A backticked name may spell a character as an escape
/// (`` `a\\b` `` is the name `a\b`), and then the text does not contain the name, so text that
/// holds a backtick and a backslash is searched instead of skipped.
fn may_spell(text: &str, name: &str) -> bool {
    text.contains(name) || (text.contains('`') && text.contains('\\'))
}

fn s4_occurrences(
    db: &dyn Db,
    file: SourceFile,
    name: &str,
    kind: S4Kind,
) -> impl Iterator<Item = Occurrence> {
    s4_occurrences_in(db, file)
        .into_iter()
        .filter(move |occurrence| occurrence.name == name && occurrence.kind == kind)
        .map(move |occurrence| Occurrence {
            file,
            range: occurrence.range,
            is_declaration: occurrence.is_declaration,
        })
}

/// Parameters and loop variables are not expressions, so their declaration site is emitted
/// explicitly. A pattern's names are `NameRef` expressions, so they come with the resolutions.
fn slot_occurrences(db: &dyn Db, item: Item<'_>, binding: BindingId, result: &mut Vec<Occurrence>) {
    let (Some(node), Some(naming), Some(hir)) = (
        item_node(db, item),
        item_naming(db, item),
        item_hir(db, item),
    ) else {
        return;
    };
    let Some(info) = naming.bindings.get(&binding) else {
        return;
    };
    let file = *item.file(db);
    let item_offset = node.text_range().start();

    let mut slot = Vec::new();
    if matches!(info.kind, BindingKind::Parameter | BindingKind::ForVariable) {
        slot.push(Occurrence {
            file,
            range: info.range + item_offset,
            is_declaration: true,
        });
    }
    let targets: BTreeSet<ExprId> = hir
        .expressions()
        .flat_map(|expression| match &expression.kind {
            // zeallot's `c(a, b) %<-% value` declares each name of its pattern.
            ExpressionKind::Assign {
                spelling: AssignSpelling::Destructure,
                target,
                ..
            } => destructure_leaves(hir, *target).unwrap_or_default(),
            ExpressionKind::Assign { target, .. } => vec![*target],
            ExpressionKind::Match { arms, .. } => hir[arms]
                .iter()
                .flat_map(|arm| hir[arm.bindings].iter().copied())
                .collect(),
            _ => Vec::new(),
        })
        .collect();
    // A call head reaches the binding its function lookup settled on, which may not be the
    // nearest one.
    let callee_targets = (!naming.callee_fallbacks.is_empty())
        .then(|| item_check(db, item))
        .flatten()
        .map(|check| &check.editor().callee_targets);
    let reaches = |expression: &ExprId, resolved: BindingId| match callee_targets
        .as_ref()
        .and_then(|targets| targets.get(expression))
    {
        Some(CalleeTarget::Slot(target)) => *target == binding,
        Some(CalleeTarget::Project | CalleeTarget::Library) => false,
        None => resolved == binding,
    };
    slot.extend(
        naming
            .resolutions
            .iter()
            .filter(|(expression, resolved)| reaches(expression, **resolved))
            .map(|(expression, _)| Occurrence {
                file,
                range: name_range(hir, *expression, &info.name) + item_offset,
                is_declaration: targets.contains(expression),
            }),
    );
    slot.sort_by_key(|occurrence| occurrence.range.start());
    slot.dedup_by_key(|occurrence| occurrence.range);
    result.extend(slot);
}

/// The part of a read that spells `name`: a data.table `..name` read inside `[` refers to the
/// variable `name`, so a rename must keep its `..` prefix.
fn name_range(hir: &Module, expression: ExprId, name: &str) -> TextRange {
    let range = hir.range(expression);
    match hir.kind(expression) {
        ExpressionKind::NameRef(spelled) if dot_dot_variable(spelled) == Some(name) => {
            TextRange::new(range.start() + TextSize::from(2), range.end())
        }
        _ => range,
    }
}

struct PositionedItem<'db> {
    db: &'db dyn Db,
    item: Item<'db>,
    item_offset: TextSize,
    relative: TextSize,
}

impl PositionedItem<'_> {
    /// Smallest first and end-inclusive, so a cursor right after a name still hits it; name
    /// references win ties.
    fn expressions_at(&self) -> Vec<ExprId> {
        let Some(hir) = item_hir(self.db, self.item) else {
            return Vec::new();
        };
        let mut containing: Vec<(TextSize, bool, ExprId)> = hir
            .expressions()
            .enumerate()
            .filter(|(_, expression)| {
                !expression.range.is_empty() && expression.range.contains_inclusive(self.relative)
            })
            .map(|(index, expression)| {
                (
                    expression.range.len(),
                    !matches!(expression.kind, ExpressionKind::NameRef(_)),
                    ExprId::new(index),
                )
            })
            .collect();
        containing.sort_unstable();
        containing.into_iter().map(|(_, _, id)| id).collect()
    }

    fn expression_at(&self) -> Option<ExprId> {
        self.expressions_at().into_iter().next()
    }
}

/// Whether a name starts at `offset`. Where it touches the name before it, as in
/// `` ...`total` `` with the comma missing, the cursor between them is on the second.
fn name_starts_at(db: &dyn Db, file: SourceFile, offset: TextSize) -> bool {
    semantics::parse(db, file)
        .syntax_node()
        .token_at_offset(offset)
        .right_biased()
        .is_some_and(|token| token.kind() == IDENT && token.text_range().start() == offset)
}

fn position_in_item(db: &dyn Db, file: SourceFile, offset: TextSize) -> Option<PositionedItem<'_>> {
    let positioned = |item, range: TextRange| PositionedItem {
        db,
        item,
        item_offset: range.start(),
        relative: offset - range.start(),
    };
    // A cursor exactly at an item's end (typing after its last token) belongs to it unless the
    // next item starts there.
    let mut touching = None;
    for &item in item_tree(db, file) {
        let Some(node) = item_node(db, item) else {
            continue;
        };
        let range = node.text_range();
        if range.contains(offset) {
            return Some(positioned(item, range));
        }
        if offset == range.end() && touching.is_none() {
            touching = Some(positioned(item, range));
        }
    }
    touching
}

/// The position completion answers for: the cursor follows what is being typed, so the item that
/// ends at it wins over one that starts there, as the `{` in `function(x) x{` does.
fn typing_position(db: &dyn Db, file: SourceFile, offset: TextSize) -> Option<PositionedItem<'_>> {
    let position = position_in_item(db, file, offset)?;
    if position.relative > TextSize::from(0) {
        return Some(position);
    }
    let before = item_tree(db, file).iter().find_map(|&item| {
        let range = item_node(db, item)?.text_range();
        (range.end() == offset).then(|| PositionedItem {
            db,
            item,
            item_offset: range.start(),
            relative: range.len(),
        })
    });
    before.or(Some(position))
}
