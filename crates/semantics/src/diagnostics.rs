use {
    crate::{
        Db, DocumentKind, Item, ItemKind, ProjectFiles, SiteRole, SourceFile, TypeDefinitions,
        annotations::{
            Annotation, AppliedReference, Slot, comment_slots, definition_keyword, inline_slots,
            lower_inline_annotation, statement_inline_site,
        },
        check::{
            ComparedFound, ExpressionNeeds, ItemCheck, LambdaContext, NativeValueKind,
            OperandExpectation, StrictOriginKind, TypeError, TypeErrorKind, alias_cycle_walk,
            column_element,
        },
        comment_annotation,
        exhaustiveness::{MatchFinding, MatchFindingKind},
        file_comment_annotations, file_conditional_writers, file_definitions, file_syntax_sites,
        file_type_definitions,
        hir::{self, ExprId, ExpressionKind, Symbol},
        infer::{FunctionMismatch, RecordMismatch, apply_definition},
        inline_annotations_enabled, item_check, item_hir, item_naming, item_spans, item_syntax,
        item_tree,
        lints::LintConfig,
        metadata::{
            declared_dependency, imported_by_name, imports_every_name, is_own_package,
            native_symbol, own_package_reaches, own_qualified_names, registered_generic,
            registered_methods,
        },
        naming::{BindingKind, ItemNaming, NamespaceRead},
        native::{NativeBlocker, NativeFix},
        package_name, parse, prelude_enabled, project_type_definitions, reads_use_method, s4,
        stubs::{
            CONDITIONAL_NAMESPACES, STANDARD_LIBRARY, StubLibrary, SymbolSet,
            dormant_namespace_exports, is_ry_type, namespace_exports, namespace_known,
            outside_prelude, stubs,
        },
        top_level::{CalleeOrigin, Effect, TopLevel, item_top_level},
        types::{
            Atomic, Binder, Bound, Constraint, FamilyResult, FrameKind, FunctionType, InferenceVar,
            Name, NativeField, NativeScalar, NumberLiteral, QueryName, RecordField, Ty, TyKind,
            TypeScheme, array_element, contains_inference_var, for_each_child_type,
            map_child_types, null, substitute_rigid, union_of,
        },
    },
    rustc_hash::{FxHashMap, FxHashSet},
    smallvec::SmallVec,
    std::{borrow::Cow, cell::OnceCell, collections::BTreeSet, mem, ops::Range},
    syntax::{
        SyntaxKind, SyntaxNode, TextRange, TextSize,
        annotation::{
            AnnotationTarget, annotation_target, directive_name, is_type_kind,
            statement_annotations,
        },
        ast::{BinaryExpr, is_expression_kind},
        is_syntactic_name, node_text, paired_comment_definition,
    },
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, salsa::SalsaValue)]
pub enum Severity {
    Error,
    Warning,
}

#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub struct Diagnostic {
    pub range: TextRange,
    pub severity: Severity,
    pub code: &'static str,
    pub message: String,
    pub related: Vec<RelatedLocation>,
    /// The one edit that resolves the finding, when it is mechanical. Editors offer it as a
    /// quick fix, so the finding and its fix cannot disagree about the range.
    pub fix: Option<Fix>,
}

impl Diagnostic {
    pub fn new(range: TextRange, severity: Severity, code: &'static str, message: String) -> Self {
        Diagnostic {
            range,
            severity,
            code,
            message,
            related: Vec::new(),
            fix: None,
        }
    }

    pub fn with_fix(
        mut self,
        applicability: Applicability,
        title: String,
        range: TextRange,
        replacement: String,
    ) -> Self {
        self.fix = Some(Fix {
            title,
            range,
            replacement,
            applicability,
        });
        self
    }
}

#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub struct Fix {
    pub title: String,
    pub range: TextRange,
    pub replacement: String,
    pub applicability: Applicability,
}

/// Whether `ry check --fix` may apply a fix without a person looking at it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, salsa::SalsaValue)]
pub enum Applicability {
    /// The edit keeps what the code means, such as `T` to `TRUE`.
    Safe,
    /// The edit guesses what the author meant, such as the nearest spelling of a name that does
    /// not exist, so it runs only with `--unsafe-fixes`.
    Unsafe,
}

/// The fixes of `diagnostics` that one pass can apply together, in source order. A fix that
/// overlaps an earlier one waits for the next pass, when the finding is computed again on the
/// edited text.
pub fn applicable_fixes(diagnostics: &[Diagnostic], include_unsafe: bool) -> Vec<&Fix> {
    let mut fixes: Vec<&Fix> = diagnostics
        .iter()
        .filter_map(|diagnostic| diagnostic.fix.as_ref())
        .filter(|fix| include_unsafe || fix.applicability == Applicability::Safe)
        .collect();
    fixes.sort_by_key(|fix| (fix.range.start(), fix.range.end()));
    let mut chosen: Vec<&Fix> = Vec::with_capacity(fixes.len());
    for fix in fixes {
        // Two insertions at one point would apply in an order nobody chose.
        let overlaps = chosen.last().is_some_and(|previous| {
            previous.range.end() > fix.range.start()
                || (previous.range.end() == fix.range.start()
                    && (previous.range.is_empty() || fix.range.is_empty()))
        });
        if !overlaps {
            chosen.push(fix);
        }
    }
    chosen
}

/// `text` with `fixes` applied; the fixes must be in source order and disjoint, as
/// [`applicable_fixes`] returns them.
pub fn apply_fixes(text: &str, fixes: &[&Fix]) -> String {
    let mut edited = String::with_capacity(text.len());
    let mut copied = 0;
    for fix in fixes {
        let (start, end) = (usize::from(fix.range.start()), usize::from(fix.range.end()));
        let (Some(before), true) = (text.get(copied..start), text.is_char_boundary(end)) else {
            continue;
        };
        edited.push_str(before);
        edited.push_str(&fix.replacement);
        copied = end;
    }
    edited.push_str(text.get(copied..).unwrap_or_default());
    edited
}

#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
pub struct RelatedLocation {
    pub file: SourceFile,
    pub range: TextRange,
    pub message: Cow<'static, str>,
}

/// A top-level binding whose value is a bare number literal, which settles it inside its own
/// statement, as a ry number in a strict file and as R's number in any other, so a later
/// statement that needs another number type cannot change it.
struct LiteralSettledBinding {
    /// The whole assignment, in file coordinates.
    statement: TextRange,
    name: Symbol,
    /// The literal as written, sign included.
    literal: String,
    /// The literal's value when it is a whole number that `I64` holds.
    whole: Option<i64>,
    settled: LiteralNumber,
    /// The ry number type that the finding asks for in its place.
    wanted: Option<NativeScalar>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiteralNumber {
    Ry(NativeScalar),
    R(Atomic),
}

impl LiteralNumber {
    fn of(db: &dyn Db, ty: Ty<'_>) -> Option<LiteralNumber> {
        match *ty.kind(db) {
            TyKind::Native(scalar) if scalar.is_number() => Some(LiteralNumber::Ry(scalar)),
            TyKind::Scalar(atomic @ (Atomic::Integer | Atomic::Double)) => {
                Some(LiteralNumber::R(atomic))
            }
            _ => None,
        }
    }

    fn name(self) -> &'static str {
        match self {
            LiteralNumber::Ry(scalar) => scalar.name(),
            LiteralNumber::R(atomic) => atomic_name(atomic),
        }
    }
}

/// The literal-settled bindings that explain a number-type finding of `item`, read where
/// `explaining_reads` places them. Only same-file bindings count, because a file's recorded
/// findings must depend on the file's own text.
fn literal_settled_bindings<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    item: Item<'db>,
    error: &TypeError<'db>,
) -> Vec<LiteralSettledBinding> {
    let explained = match &error.kind {
        TypeErrorKind::Mismatch {
            expected: first,
            found: second,
        }
        | TypeErrorKind::UnsupportedOperandPair {
            left: first,
            right: second,
            ..
        }
        | TypeErrorKind::ArrayOperands {
            left: first,
            right: second,
            ..
        }
        | TypeErrorKind::NumberOperands {
            left: first,
            right: Some(second),
            ..
        } => match (
            LiteralNumber::of(db, *first),
            LiteralNumber::of(db, *second),
        ) {
            (Some(LiteralNumber::R(_)), Some(LiteralNumber::R(_))) => return Vec::new(),
            (Some(first), Some(second)) if first != second => [Some(first), Some(second)],
            _ => return Vec::new(),
        },
        TypeErrorKind::CallbackShape { mismatch } => match mismatch.as_ref() {
            FunctionMismatch::Parameter {
                passed,
                accepts,
                constraint,
                ..
            } => {
                let wanted = match constraint {
                    Some(Constraint::Frac) => Some(LiteralNumber::Ry(NativeScalar::F64)),
                    _ => LiteralNumber::of(db, *accepts),
                };
                match (LiteralNumber::of(db, *passed), wanted) {
                    (Some(passed @ LiteralNumber::R(_)), Some(LiteralNumber::Ry(_))) => {
                        [Some(passed), wanted]
                    }
                    _ => return Vec::new(),
                }
            }
            _ => return Vec::new(),
        },
        TypeErrorKind::LiteralOutOfRange { expected } => [LiteralNumber::of(db, *expected), None],
        _ => return Vec::new(),
    };
    if explained == [None, None] {
        return Vec::new();
    }
    let (Some(module), Some(naming)) = (item_hir(db, item), item_naming(db, item)) else {
        return Vec::new();
    };
    let reads = explaining_reads(module, error.range);
    if reads.is_empty() {
        return Vec::new();
    }
    // In a package a read inside a function sees the project-wide definition, not the file's.
    let package = *file.kind(db) == DocumentKind::Package;
    let mut found: Vec<LiteralSettledBinding> = Vec::new();
    for (expression, name) in &naming.non_locals {
        if !reads.contains(expression) {
            continue;
        }
        let deferred = naming.deferred_non_locals.contains(expression);
        if deferred && package {
            continue;
        }
        let Some(mut binding) = literal_settled_binding(db, file, item, *name, deferred) else {
            continue;
        };
        binding.wanted = explained.iter().find_map(|&number| match number {
            Some(LiteralNumber::Ry(scalar)) if number != Some(binding.settled) => Some(scalar),
            _ => None,
        });
        if explained.contains(&Some(binding.settled))
            && !found
                .iter()
                .any(|known| known.statement == binding.statement)
        {
            found.push(binding);
        }
    }
    found
}

/// The expressions a finding at `range` is about: the expression it underlines, the operands of
/// an operator it underlines, the other operand of an operator one of whose operands it
/// underlines, and the other arguments of a call whose function argument holds it (a fold's
/// initial state).
fn explaining_reads(module: &hir::Module, range: TextRange) -> Vec<ExprId> {
    let mut reads = Vec::new();
    for (index, expression) in module.expressions().enumerate() {
        if expression.range == range {
            reads.push(ExprId::new(index));
        }
        match *expression.kind {
            ExpressionKind::Binary { lhs, rhs, .. } => {
                if expression.range == range {
                    reads.extend([lhs, rhs]);
                } else if module.range(lhs) == range {
                    reads.push(rhs);
                } else if module.range(rhs) == range {
                    reads.push(lhs);
                }
            }
            ExpressionKind::Call { arguments, .. } => {
                let is_function =
                    |value: ExprId| matches!(module.kind(value), ExpressionKind::Function { .. });
                let values = module[arguments]
                    .iter()
                    .filter_map(|argument| argument.value);
                if values
                    .clone()
                    .any(|value| is_function(value) && module.range(value).contains_range(range))
                {
                    reads.extend(values.filter(|value| !is_function(*value)));
                }
            }
            _ => {}
        }
    }
    reads
}

/// The binding of `name` that a read in `item` sees, when it is in `file`, carries no annotation,
/// and is a bare number literal, without `L` where its export settled as a ry number.
fn literal_settled_binding<'db>(
    db: &'db dyn Db,
    file: SourceFile,
    item: Item<'db>,
    name: Symbol,
    deferred: bool,
) -> Option<LiteralSettledBinding> {
    let binder = crate::reaching_writer(db, item, name.as_str(), deferred)?;
    if *binder.file(db) != file || crate::item_annotations(db, binder).root.is_some() {
        return None;
    }
    let module = item_hir(db, binder).as_ref()?;
    let root = module.root?;
    let ExpressionKind::Assign { target, value, .. } = *module.kind(root) else {
        return None;
    };
    if !matches!(module.kind(target), ExpressionKind::NameRef(target) if *target == name) {
        return None;
    }
    let (operand, negative) = match module.kind(value) {
        ExpressionKind::Unary {
            operator: hir::UnaryOperator::Minus,
            operand,
        } => (*operand, true),
        _ => (value, false),
    };
    let ExpressionKind::Literal(hir::LiteralKind::Integer(text) | hir::LiteralKind::Double(text)) =
        module.kind(operand)
    else {
        return None;
    };
    let literal = NumberLiteral::parse(&module[text], negative)?;
    let settled = LiteralNumber::of(db, crate::global_scheme(db, binder).body)?;
    if literal.integer && matches!(settled, LiteralNumber::Ry(_)) {
        return None;
    }
    let position =
        *crate::item_tree_positions(db, file).get(&salsa::plumbing::AsId::as_id(&binder))?;
    let offset = item_spans(db, file)
        .get(usize::try_from(position).ok()?)?
        .range
        .start();
    let value_range = module.range(value) + offset;
    let written = file
        .text(db)
        .get(usize::from(value_range.start())..usize::from(value_range.end()))?;
    Some(LiteralSettledBinding {
        statement: module.range(root) + offset,
        name,
        literal: written.to_owned(),
        whole: literal
            .whole
            .and_then(|whole| i128::try_from(whole).ok())
            .map(|whole| if negative { -whole } else { whole })
            .and_then(|whole| i64::try_from(whole).ok()),
        settled,
        wanted: None,
    })
}

/// How to give a literal-settled binding the other ry number type, appended to the finding. A
/// rewritten literal is offered only when the other type holds its value exactly.
fn literal_settled_advice(binding: &LiteralSettledBinding) -> String {
    const F64_EXACT: u64 = 1 << 53;
    let name = binding.name;
    let literal = &binding.literal;
    match binding.settled {
        LiteralNumber::R(_) => match binding.wanted {
            Some(NativeScalar::I64) if binding.whole.is_some() => {
                format!(". To make `{name}` an `I64`, annotate `{name}: I64 <- {literal}`")
            }
            Some(NativeScalar::F64) => {
                format!(". To make `{name}` an `F64`, annotate `{name}: F64 <- {literal}`")
            }
            _ => String::new(),
        },
        LiteralNumber::Ry(NativeScalar::I64) => {
            let digits = literal.strip_prefix('-').unwrap_or(literal);
            let exact = binding
                .whole
                .is_some_and(|whole| whole.unsigned_abs() <= F64_EXACT);
            match exact && digits.bytes().all(|byte| byte.is_ascii_digit()) {
                true => format!(
                    ". To make `{name}` an `F64`, write `{literal}.0`, or annotate `{name}: F64 <- {literal}`"
                ),
                false => {
                    format!(". To make `{name}` an `F64`, annotate `{name}: F64 <- {literal}`")
                }
            }
        }
        LiteralNumber::Ry(_) => match binding.whole {
            Some(whole) => format!(". To make `{name}` an `I64`, write `{whole}`"),
            None => String::new(),
        },
    }
}

/// Derives every fact a later pass reads from the file's tree. A cold pass calls this for
/// every file across all cores first, so a later check that reaches another file finds its
/// facts memoized instead of walking that file's tree on the checking thread.
pub fn derive_from_syntax(db: &dyn Db, file: SourceFile, lints: &LintConfig) {
    let _ = crate::metadata::file_attached_namespaces(db, file);
    let _ = file_error_ranges(db, file);
    let _ = file_annotation_references(db, file);
    let _ = agreement_candidates(db, file);
    let _ = definition_agreement_candidates(db, file);
    let _ = crate::lints::file_syntax_lints(db, file, *lints);
    let _ = crate::file_typing_mode(db, file);
    warm_project_folds(db, file);
    let _ = parse_stage_diagnostics(db, file);
    for &item in item_tree(db, file) {
        let _ = crate::item_hir(db, item);
        let _ = crate::item_annotations(db, item);
        let _ = crate::item_syntax_flags(db, item);
    }
}

/// Pure functions of the parse, served by a host's fast publication wave.
/// [`file_diagnostics`] starts from the same set, so that wave stays a subset.
#[salsa::tracked(returns(clone))]
pub fn parse_stage_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();

    let parsed = parse(db, file);
    for error in parsed.errors() {
        diagnostics.push(Diagnostic::new(
            error.range,
            Severity::Error,
            // The code names whose grammar broke (R or `#:`), not which stage noticed.
            if error.in_annotation {
                "annotation"
            } else {
                "syntax-error"
            },
            error.message.clone(),
        ));
    }

    for (range, value) in crate::file_typing_directives(db, file).1 {
        diagnostics.push(Diagnostic::new(range, Severity::Error, "annotation", format!(
                "unknown typing directive `{value}`. Use `# typing: on`, `# typing: off`, or `# typing: strict`"
            )));
    }

    let root = parsed.syntax_node();
    let sites = file_syntax_sites(db, file);
    for node in sites.nodes(&root, SiteRole::Annotation) {
        let Some(annotation) = comment_annotation(db, file, &node) else {
            continue;
        };
        for (message, range) in &annotation.errors {
            diagnostics.push(Diagnostic::new(
                *range,
                Severity::Error,
                "annotation",
                message.clone(),
            ));
        }
        if !annotation.definitions.is_empty() && node.parent().as_ref() != Some(&root) {
            diagnostics.push(Diagnostic::new(
                node.text_range(),
                Severity::Error,
                "annotation",
                "type definition blocks are only allowed at the top level of a file".to_owned(),
            ));
        }
    }
    for node in sites
        .nodes(&root, SiteRole::TypeDefinition)
        .into_iter()
        .filter(|node| node.parent().as_ref() != Some(&root))
    {
        diagnostics.push(Diagnostic::new(
            node.text_range(),
            Severity::Error,
            "annotation",
            "type definitions are only allowed at the top level of a file".to_owned(),
        ));
    }
    diagnostics.extend(dangling_annotation_diagnostics(db, file));
    diagnostics.extend(inline_annotation_diagnostics(db, file));
    diagnostics.extend(ry_syntax_diagnostics(db, file));
    diagnostics
}

/// Records, tuples, tags and `match` have no meaning in R, so a project that turned
/// inline annotations off to stay runnable by R hears about each one. They are still
/// typed, but `match` coverage is not counted.
fn ry_syntax_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let sites = file_syntax_sites(db, file);
    if !sites.any(SiteRole::RySyntax) || inline_annotations_enabled(db) {
        return Vec::new();
    }
    let sites = sites.nodes(&parse(db, file).syntax_node(), SiteRole::RySyntax);
    sites
        .iter()
        .map(|node| {
            let (what, range) = match node.kind() {
                SyntaxKind::RECORD_EXPR => ("record", node.text_range()),
                SyntaxKind::TUPLE_EXPR => ("tuple", node.text_range()),
                SyntaxKind::ARRAY_EXPR => ("List", node.text_range()),
                SyntaxKind::TAG_EXPR => ("tag", node.text_range()),
                // The arms can be long, so the head `match (x)` stands for the expression.
                _ => {
                    let head_end = node
                        .children()
                        .find(|child| is_expression_kind(child.kind()))
                        .map_or(node.text_range().end(), |scrutinee| scrutinee.text_range().end());
                    ("`match`", TextRange::new(node.text_range().start(), head_end))
                }
            };
            Diagnostic::new(
                range,
                Severity::Warning,
                "ry-syntax",
                format!(
                    "this {what} is ry syntax that R cannot run, and inline annotations are turned off (`[check] inline-annotations = false`) to keep code runnable by R. Rewrite it in plain R, or turn inline annotations back on"
                ),
            )
        })
        .collect()
}

/// An inline annotation's lowering errors, like a `#:` block's. Turned off, each inline
/// annotation instead warns that it types nothing, because the code still cannot run
/// under R and the author should know the annotation is not checked.
fn inline_annotation_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let recorded = file_syntax_sites(db, file);
    // A `@pure` marker is an inline annotation on a function that is not otherwise an
    // inline site, so it alone can make a file need the turned-off warning.
    if !recorded.any(SiteRole::InlineSite) && !recorded.any(SiteRole::InlineAnnotation) {
        return Vec::new();
    }
    let root = parse(db, file).syntax_node();
    let mut diagnostics = Vec::new();
    if !inline_annotations_enabled(db) {
        for node in recorded.nodes(&root, SiteRole::InlineAnnotation) {
            diagnostics.push(Diagnostic::new(
                node.text_range(),
                Severity::Warning,
                "inline-annotation",
                "inline type annotations are turned off (`[check] inline-annotations = false`), so this one is not checked. R itself cannot run this code: delete the annotation, or turn inline annotations back on".to_owned(),
            ));
        }
        return diagnostics;
    }
    for site in &recorded.nodes(&root, SiteRole::InlineSite) {
        for (message, range) in lower_inline_annotation(db, site).errors {
            diagnostics.push(Diagnostic::new(
                range,
                Severity::Error,
                "annotation",
                message,
            ));
        }
    }
    diagnostics
}

/// An annotation must be followed on the next line by the expression it types: a statement, a
/// braceless body or `if` branch, a parenthesized expression, or an argument's value.
fn dangling_annotation_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let parsed = parse(db, file);
    let root = parsed.syntax_node();
    let mut diagnostics = Vec::new();
    let sites = file_syntax_sites(db, file);
    // Only a sequence with an annotation among its statements can hold a dangling one.
    let sequences = sites.nodes(&root, SiteRole::AnnotatedSequence);
    for sequence in &sequences {
        for (node, target) in statement_annotations(sequence) {
            if let Some(diagnostic) = misplaced_pure_diagnostic(sequence, &node, &target) {
                diagnostics.push(diagnostic);
            }
            if let Some(diagnostic) = dangling_annotation_diagnostic(db, file, &node, target) {
                diagnostics.push(diagnostic);
            }
        }
    }
    // A `#:` trailing code, as in `x <- 1 #: integer`, parses inside that code's node, so no
    // sequence above lists it.
    for node in sites.nodes(&root, SiteRole::Annotation) {
        let in_sequence = node.parent().is_some_and(|parent| {
            matches!(
                parent.kind(),
                SyntaxKind::SOURCE_FILE | SyntaxKind::BRACE_EXPR | SyntaxKind::ARGUMENT_LIST
            )
        });
        if in_sequence {
            continue;
        }
        let target = annotation_target(&node);
        if matches!(target, AnnotationTarget::AfterCode)
            && let Some(diagnostic) = dangling_annotation_diagnostic(db, file, &node, target)
        {
            diagnostics.push(diagnostic);
        }
    }
    diagnostics
}

/// `@pure` marks a top-level binding, which strict mode's top-level rule and lazy constants read;
/// anywhere else it would declare nothing.
fn misplaced_pure_diagnostic(
    sequence: &SyntaxNode,
    annotation: &SyntaxNode,
    target: &AnnotationTarget,
) -> Option<Diagnostic> {
    let AnnotationTarget::Attached(statement) = target else {
        return None;
    };
    let directive = annotation.children().find(|child| {
        child.kind() == SyntaxKind::ANNOTATION_DIRECTIVE && directive_name(child) == "pure"
    })?;
    let binds_a_name = BinaryExpr::cast(statement.clone()).is_some_and(|binary| {
        let target = match binary.operator().map(|operator| operator.kind()) {
            Some(SyntaxKind::LESS_MINUS | SyntaxKind::EQ) => binary.lhs(),
            Some(SyntaxKind::MINUS_GREATER) => binary.rhs(),
            _ => None,
        };
        // `"name" <- value` binds `name` too.
        target.is_some_and(|target| match target.kind() {
            SyntaxKind::NAME => true,
            SyntaxKind::LITERAL => target
                .first_token()
                .is_some_and(|token| token.kind() == SyntaxKind::STRING),
            _ => false,
        })
    });
    if sequence.kind() == SyntaxKind::SOURCE_FILE && binds_a_name {
        return None;
    }
    Some(Diagnostic::new(
        directive.text_range(),
        Severity::Warning,
        "annotation",
        "`@pure` declares nothing here. It marks a top-level definition, such as `name <- function(...)`, as safe to call while the package loads; put it above one, or remove it".to_owned(),
    ))
}

fn dangling_annotation_diagnostic(
    db: &dyn Db,
    file: SourceFile,
    node: &SyntaxNode,
    target: AnnotationTarget,
) -> Option<Diagnostic> {
    let annotation = comment_annotation(db, file, node)?;
    if !annotation.definitions.is_empty()
        || annotation.strict.is_some()
        || !annotation.errors.is_empty()
        || !annotation.typing_errors.is_empty()
    {
        return None;
    }
    let message = match target {
        AnnotationTarget::Attached(_) => {
            if node.children().next().is_none() {
                "a `#:` typing comment must include a type expression"
            } else {
                return None;
            }
        }
        AnnotationTarget::BlankLineSeparated => {
            "a `#:` typing comment cannot be separated from its expression by an empty line"
        }
        AnnotationTarget::AfterCode => {
            "this `#:` comment follows code on its line, so it annotates nothing. Put it on its own line, directly above the expression it describes"
        }
        AnnotationTarget::Dangling => {
            // Almost always a `#:` block placed above a roxygen2 block, so name the fix.
            "a `#:` typing comment must be followed immediately by an expression. Put it directly above the definition, below any roxygen2 block"
        }
    };
    Some(Diagnostic::new(
        node.text_range(),
        Severity::Error,
        "annotation",
        message.to_owned(),
    ))
}

/// Name → index of the earliest item whose top-level frame writes it. Conditional
/// writes count: they create the document's slot just like unconditional ones.
#[salsa::tracked(returns(ref))]
fn frame_slot_positions(db: &dyn Db, file: SourceFile) -> FxHashMap<Symbol, usize> {
    let mut positions = FxHashMap::default();
    for (index, &item) in item_tree(db, file).iter().enumerate() {
        let Some(naming) = item_naming(db, item) else {
            continue;
        };
        for binding in naming.bindings.values() {
            if binding.kind != BindingKind::TopLevel {
                continue;
            }
            positions.entry(binding.name).or_insert(index);
        }
    }
    positions
}

/// The ranges of the file's R syntax errors. Annotation-grammar errors leave their
/// statement intact, so they are not here.
#[salsa::tracked(returns(ref))]
fn file_error_ranges(db: &dyn Db, file: SourceFile) -> Vec<TextRange> {
    parse(db, file)
        .errors()
        .iter()
        .filter(|error| !error.in_annotation)
        .map(|error| error.range)
        .collect()
}

/// Derives the file's share of every project-wide map a single file's check folds, so a host
/// can spread that work across cores before the first check. Without it, the first check
/// derives the share of every file of the project on one thread.
pub fn warm_project_folds(db: &dyn Db, file: SourceFile) {
    file_definitions(db, file);
    file_conditional_writers(db, file);
    file_type_definitions(db, file);
    type_declaration_names(db, file);
    file_global_variable_declarations(db, file);
}

/// The file's share of every project-wide fold, spelled out so that two runs can compare it
/// without sharing a database. A file whose shares and top-level text are unchanged changes no
/// fold, so a check of another file that reached it through no interface edge reads the same
/// facts. A new fold over the project's files must add its per-file share here.
pub fn project_fold_shares(db: &dyn Db, file: SourceFile) -> Vec<String> {
    let mut shares = Vec::new();
    for &(name, item) in file_definitions(db, file) {
        shares.push(format!("definition {} {:?}", name.as_str(), item.kind(db)));
    }
    for &(name, _) in file_conditional_writers(db, file) {
        shares.push(format!("writer {}", name.as_str()));
    }
    let text = file.text(db);
    for (name, range) in type_declaration_sites(db, file) {
        let declaration = text
            .get(std::ops::Range::<usize>::from(*range))
            .unwrap_or_default();
        shares.push(format!("type {name} {declaration}"));
    }
    for name in file_global_variable_declarations(db, file) {
        shares.push(format!("global {name}"));
    }
    let mut generics: Vec<&String> = crate::file_s3_generics(db, file).iter().collect();
    generics.sort_unstable();
    for name in generics {
        shares.push(format!("generic {name}"));
    }
    for namespace in crate::metadata::file_attached_namespaces(db, file) {
        shares.push(format!("attached {namespace}"));
    }
    shares
}

#[salsa::tracked(returns(clone))]
pub fn file_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let mut diagnostics = parse_stage_diagnostics(db, file);

    // A statement with an R syntax error reports nothing else: its names and types
    // are suspect. Annotation-grammar errors leave the statement intact.
    let broken_ranges = file_error_ranges(db, file);
    let is_broken = |range: TextRange| {
        broken_ranges
            .iter()
            .any(|error| error.start() <= range.end() && range.start() <= error.end())
    };

    for (item_index, span) in item_spans(db, file).iter().enumerate() {
        if is_broken(span.range) {
            continue;
        }
        let item = span.item;
        let offset = span.range.start();
        let Some(check) = item_check(db, item) else {
            continue;
        };
        for error in &check.errors {
            let range = error.range + offset;
            let diagnostic = Diagnostic::new(
                range,
                Severity::Error,
                "type-mismatch",
                render_type_error_message(db, error),
            );
            let fix = misspelling_fix(file.text(db), range, &error.kind)
                .or_else(|| native_literal_fix(db, file.text(db), range, &error.kind));
            let mut diagnostic = match fix {
                Some((title, at, replacement)) => {
                    diagnostic.with_fix(Applicability::Unsafe, title, at, replacement)
                }
                None => diagnostic,
            };
            let settled = literal_settled_bindings(db, file, item, error);
            if let [binding] = settled.as_slice() {
                diagnostic
                    .message
                    .push_str(&literal_settled_advice(binding));
            }
            for binding in settled {
                diagnostic.related.push(RelatedLocation {
                    file,
                    range: binding.statement,
                    message: Cow::Owned(format!(
                        "`{}` was settled as `{}` here, by the literal `{}`",
                        binding.name,
                        binding.settled.name(),
                        binding.literal
                    )),
                });
            }
            if let TypeErrorKind::OpaqueOutsideHome { opaque, .. } = &error.kind
                && let Some(home) = opaque.home
            {
                diagnostic.related.push(RelatedLocation {
                    file: home,
                    range: opaque.site,
                    message: Cow::Borrowed("the type is declared opaque here"),
                });
            }
            diagnostics.push(diagnostic);
        }
        // Without inline annotations, records, tags and `match` are reported as `ry-syntax`
        // and their coverage is not counted.
        if !check.match_findings.is_empty() && inline_annotations_enabled(db) {
            for finding in &check.match_findings {
                diagnostics.push(match_finding_diagnostic(file.text(db), finding, offset));
            }
        }
        let Some(module) = item_hir(db, item) else {
            continue;
        };
        let Some(naming) = item_naming(db, item) else {
            continue;
        };
        for unused in &naming.extras().unused_assignments {
            let range = unused.range + offset;
            diagnostics.push(Diagnostic::new(
                range,
                Severity::Warning,
                "unused",
                format!("`{}` is assigned but never used", unused.name),
            ));
        }
        for target in &naming.extras().invalid_assignment_targets {
            let range = target.range + offset;
            // A trailing operator pulled the next line in only if the break falls after
            // the operator; a break before it is an ordinary continuation.
            let dangling_operator = target.operand_gap.is_some_and(|gap| {
                file.text(db)
                    .get(usize::from(gap.start() + offset)..usize::from(gap.end() + offset))
                    .is_some_and(|between| {
                        let through_operator = between.trim_end_matches(char::is_whitespace);
                        between[through_operator.len()..].contains('\n')
                    })
            });
            let hint = if dangling_operator {
                ". The operator at the end of this line pulled the next line in as its right-hand side"
            } else {
                ""
            };
            diagnostics.push(Diagnostic::new(
                range,
                Severity::Error,
                "syntax-error",
                format!("this is a value, not a name, so nothing can be assigned to it{hint}"),
            ));
        }
        // The arm body reads every name the pattern binds, so an alternative that leaves one
        // out would run the body with that name unset or holding a stale value.
        for mismatch in &naming.extras().or_pattern_mismatches {
            diagnostics.push(Diagnostic::new(
                mismatch.range + offset,
                Severity::Error,
                "syntax-error",
                format!(
                    "this alternative does not bind `{}`, but another alternative of the `|` pattern does. Every alternative must bind the same names",
                    mismatch.name
                ),
            ));
        }
        // R errors on a read with no prior write. A top-level variable's unwritten path falls
        // through to the enclosing environment, and so does a function's when a binding of the
        // name exists outside it (an enclosing function's slot never reaches this list).
        let context = OnceCell::new();
        for expression in &naming.maybe_undefined {
            let Some(binding) = naming
                .resolutions
                .get(expression)
                .and_then(|slot| naming.bindings.get(slot))
            else {
                continue;
            };
            if binding.kind == BindingKind::TopLevel {
                continue;
            }
            let fallback = classify_name_read(
                db,
                context.get_or_init(|| read_context(db, file)),
                item_index,
                naming,
                binding.name,
                true,
                false,
            );
            let message = match fallback {
                NonLocalRead::Unresolved { .. } => format!(
                    "`{}` is only assigned on some paths here, so this read can find nothing",
                    display_name(&binding.name)
                ),
                _ if check.function_fallback_reads.contains(expression) => format!(
                    "`{name}` is only assigned on some paths here, so on the others this reads the function `{name}`",
                    name = display_name(&binding.name)
                ),
                _ => continue,
            };
            let range = module.range(*expression) + offset;
            diagnostics.push(Diagnostic::new(
                range,
                Severity::Warning,
                "maybe-undefined",
                message,
            ));
        }
        for (expression, read) in &naming.namespace_reads {
            let Some(message) = namespace_read_message(db, read) else {
                continue;
            };
            let range = module.range(*expression) + offset;
            diagnostics.push(Diagnostic::new(
                range,
                Severity::Warning,
                "unresolved",
                message,
            ));
        }
        for expression in module.expression_ids() {
            let ExpressionKind::Call { callee, arguments } = module.kind(expression) else {
                continue;
            };
            if s4::methods_function(module, *callee) != Some("new")
                || naming.resolutions.contains_key(callee)
            {
                continue;
            }
            let arguments = &module[arguments];
            let names: SmallVec<[Option<Symbol>; 8]> = arguments
                .iter()
                .map(|argument| module.argument_name(argument))
                .collect();
            let matched = crate::match_r_arguments(
                s4::NEW_FORMALS,
                names.iter().map(|name| name.map(Symbol::as_str)),
                crate::MatchMode::Partial,
            );
            let Some(class_index) = matched.formals[0] else {
                continue;
            };
            let Some(class) = arguments[class_index]
                .value
                .and_then(|value| s4::string(module, value))
            else {
                continue;
            };
            let Some(slots) = s4::class_slots(db, file, QueryName::new(db, Name::new(db, class)))
            else {
                continue;
            };
            for (index, argument) in arguments.iter().enumerate() {
                let (Some(name), Some(name_range)) =
                    (names[index], module.argument_name_range(argument))
                else {
                    continue;
                };
                if index == class_index || slots.contains(&name) {
                    continue;
                }
                let advice = match nearest_name(&name, slots.iter().map(|slot| slot.as_str())) {
                    Some(nearest) => format!(". Did you mean `{nearest}`?"),
                    None if slots.is_empty() => ". It has no slots".to_owned(),
                    None => format!(
                        ". Its slots are {}",
                        quoted_list(slots.iter().map(|slot| slot.as_str()))
                    ),
                };
                diagnostics.push(Diagnostic::new(
                    name_range + offset,
                    Severity::Error,
                    "type-mismatch",
                    format!("class `{class}` has no slot `{name}`{advice}"),
                ));
            }
        }
        if let Some((range, message)) = s3_method_finding(db, item, module) {
            diagnostics.push(Diagnostic::new(
                range + offset,
                Severity::Warning,
                "s3-method-signature",
                message,
            ));
        }
        // Immediate reads see only slots created by earlier statements; reads inside a
        // nested function run after the frame settled, so any slot in the document
        // resolves them (including self-recursion).
        for (expression, name) in &naming.non_locals {
            if check.column_misses.contains_key(expression) {
                continue;
            }
            let NonLocalRead::Unresolved { suggestion } =
                non_local_read(db, file, item_index, *expression)
            else {
                continue;
            };
            let range = module.range(*expression) + offset;
            let display = display_name(name);
            // Only a library name can be missing because the prelude is off, so the setting is
            // read for no other name.
            if namespace_exports(db, STANDARD_LIBRARY, name.as_str()) && !prelude_enabled(db) {
                let qualified = format!("{STANDARD_LIBRARY}::{display}");
                diagnostics.push(with_name_fix(
                    Diagnostic::new(range, Severity::Warning, "unresolved", format!(
                        "`{display}` is in ry's standard library, which `[check] prelude = false` \
                         keeps out of scope. Write `{qualified}`"
                    )),
                    Some(&qualified),
                ));
                continue;
            }
            let hint = suggestion
                .as_ref()
                .map(|nearest| format!(". Did you mean `{nearest}`?"))
                .unwrap_or_default();
            let message = match display.split_once('.') {
                Some((module, member)) if STANDARD_MODULES.contains(&module) => {
                    format!("ry's standard library has no function `{member}` in `{module}`{hint}")
                }
                _ => format!(
                    "I could not resolve `{display}` in this package, its imports, or builtins{hint}"
                ),
            };
            diagnostics.push(with_name_fix(
                Diagnostic::new(range, Severity::Warning, "unresolved", message),
                suggestion.as_deref(),
            ));
        }
        // A name inside a frame query is a column first, and R falls back to the enclosing
        // scope only for a non-column, so a miss is reported only when nothing defines it.
        for (expression, miss) in check.column_misses.iter() {
            let Some(name) = naming
                .non_locals
                .get(expression)
                .or_else(|| naming.quiet_reads.get(expression))
            else {
                continue;
            };
            let NonLocalRead::Unresolved { suggestion } = classify_non_local_read(
                db,
                context.get_or_init(|| read_context(db, file)),
                item_index,
                check,
                naming,
                expression,
                *name,
            ) else {
                continue;
            };
            let suggestion =
                nearest_name(name, miss.columns.iter().map(String::as_str)).or(suggestion);
            let hint = suggestion
                .as_ref()
                .map(|nearest| format!(". Did you mean `{nearest}`?"))
                .unwrap_or_default();
            let subject = match &miss.frame {
                Some(frame) => format!("the frame `{frame}`"),
                None => "this frame".to_owned(),
            };
            let range = module.range(*expression) + offset;
            diagnostics.push(with_name_fix(
                Diagnostic::new(
                    range,
                    Severity::Warning,
                    "unresolved",
                    format!(
                        "{subject} has no column `{}`, and nothing else defines that name{hint}",
                        display_name(name)
                    ),
                ),
                suggestion.as_deref(),
            ));
        }
    }

    if *file.kind(db) == DocumentKind::Script {
        diagnostics.extend(script_unused_bindings(db, file));
    }
    diagnostics.extend(duplicate_binding_diagnostics(db, file));
    diagnostics.extend(duplicate_type_diagnostics(db, file));
    diagnostics.extend(unknown_type_diagnostics(db, file));
    diagnostics.extend(type_definition_diagnostics(db, file));
    diagnostics.extend(annotation_rule_diagnostics(db, file));
    diagnostics.extend(annotation_agreement_diagnostics(db, file));

    diagnostics.sort_by_key(|diagnostic| (diagnostic.range.start(), diagnostic.range.end()));
    diagnostics
}

/// Shared by the ordinary check and strict mode so they cannot disagree.
/// `Tolerated`: undefined, but silenced by an attached package whose exports
/// cannot be known; strict mode reports exactly these.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
enum NonLocalRead {
    Resolvable,
    Tolerated,
    Unresolved { suggestion: Option<String> },
}

/// Each item's non-local reads that do not resolve, by item position, classified once: the
/// ordinary check reports the unresolved ones and strict mode the tolerated ones, and the
/// classification probes several project-wide name tables per read.
#[salsa::tracked(returns(ref))]
fn file_unresolved_non_locals(db: &dyn Db, file: SourceFile) -> Vec<Vec<(ExprId, NonLocalRead)>> {
    let context = read_context(db, file);
    item_spans(db, file)
        .iter()
        .enumerate()
        .map(|(item_index, span)| {
            let (Some(check), Some(naming)) =
                (item_check(db, span.item), item_naming(db, span.item))
            else {
                return Vec::new();
            };
            naming
                .non_locals
                .iter()
                .filter_map(|(expression, name)| {
                    let read = classify_non_local_read(
                        db, &context, item_index, check, naming, expression, *name,
                    );
                    (read != NonLocalRead::Resolvable).then_some((*expression, read))
                })
                .collect()
        })
        .collect()
}

/// How the non-local read at `expression` of the item at `item_index` resolves.
fn non_local_read(
    db: &dyn Db,
    file: SourceFile,
    item_index: usize,
    expression: ExprId,
) -> &NonLocalRead {
    file_unresolved_non_locals(db, file)
        .get(item_index)
        .and_then(|reads| reads.iter().find(|(read, _)| *read == expression))
        .map_or(&NonLocalRead::Resolvable, |(_, read)| read)
}

/// What every read in a file consults, fetched once per file rather than once per read.
struct ReadContext<'db> {
    file: SourceFile,
    positions: &'db FxHashMap<Symbol, usize>,
    files: Option<ProjectFiles>,
    test_files: Option<ProjectFiles>,
    library: Option<&'db StubLibrary<'db>>,
    super_globals: &'db BTreeSet<Symbol>,
    /// Nearly every unresolved candidate probes these.
    package: Option<PackageDefinitions<'db>>,
}

/// The package's top-level definitions and its definitions made inside a condition.
struct PackageDefinitions<'db> {
    top_level: crate::Definitions<'db>,
    conditional: &'db FxHashMap<Symbol, Vec<Item<'db>>>,
}

fn read_context(db: &dyn Db, file: SourceFile) -> ReadContext<'_> {
    let files = ProjectFiles::try_get(db);
    ReadContext {
        file,
        positions: frame_slot_positions(db, file),
        files,
        test_files: files.filter(|_| {
            matches!(
                *file.kind(db),
                DocumentKind::Test | DocumentKind::TestHelper
            )
        }),
        library: stubs(db),
        super_globals: super_globals(db, file),
        package: files.map(|files| PackageDefinitions {
            top_level: crate::package_definitions(db, files),
            conditional: crate::conditional_slot_items(db, files),
        }),
    }
}

/// Guards run cheapest first: most non-local reads resolve through frame slots.
fn classify_non_local_read(
    db: &dyn Db,
    context: &ReadContext<'_>,
    item_index: usize,
    check: &ItemCheck<'_>,
    naming: &ItemNaming,
    expression: &ExprId,
    symbol: Symbol,
) -> NonLocalRead {
    if check.masked_reads.contains(expression) {
        return NonLocalRead::Resolvable;
    }
    let deferred = naming.deferred_non_locals.contains(expression)
        || naming.extras().deferred_quiet_reads.contains(expression);
    let native = naming.extras().native_routine_reads.contains(expression);
    classify_name_read(db, context, item_index, naming, symbol, deferred, native)
}

/// How a read of `symbol` that no slot of the item serves resolves: `deferred` when it runs
/// after the file's frame settled (inside a function), `native` when it names a routine.
fn classify_name_read(
    db: &dyn Db,
    context: &ReadContext<'_>,
    item_index: usize,
    naming: &ItemNaming,
    symbol: Symbol,
    deferred: bool,
    native: bool,
) -> NonLocalRead {
    let name = symbol.as_str();
    let file = context.file;
    if let Some(&earliest) = context.positions.get(&symbol)
        && (earliest < item_index || deferred)
    {
        return NonLocalRead::Resolvable;
    }
    if R6_INJECTED_BINDINGS.contains(&name) && *file_defines_r6_class(db, file) {
        return NonLocalRead::Resolvable;
    }
    if DISPATCH_VARIABLES.contains(&name) && deferred {
        return NonLocalRead::Resolvable;
    }
    if native_symbol(db, name, native) {
        return NonLocalRead::Resolvable;
    }
    let files = context.files;
    let test_files = context.test_files;
    let package_binds = |_: &str| {
        context.package.as_ref().is_some_and(|package| {
            package.top_level.contains_key(&symbol) || package.conditional.contains_key(&symbol)
        })
    };
    if crate::package_scheme_exists_in(db, context.library, symbol, package_binds)
        || test_files.is_some_and(|_| crate::name_layer(db, symbol, true).binds())
        || context.super_globals.contains(&symbol)
        || crate::sourced_definition(db, file, symbol).is_some()
        || crate::session::resolves(db, file, symbol, deferred)
        || files.is_some_and(|files| project_global_variable_declarations(db, files).contains(name))
        || imported_by_name(db, name)
    {
        return NonLocalRead::Resolvable;
    }
    // An attached package ry knows nothing about may export any name, including one a
    // letter away from a project name (stringi's `stri_dup` beside stringr's `str_dup`),
    // so the blanket tolerance wins over the near-miss heuristic.
    if imports_every_name(db) {
        return NonLocalRead::Tolerated;
    }
    // A near-miss of a name the project itself binds (including the item's locals and
    // parameters) is checked before the stub corpus because it is the likelier intent.
    let project_typo = files
        .and_then(|files| {
            project_typo_suggestion(db, files, Name::new(db, name), test_files.is_some())
        })
        .or_else(|| {
            nearest_name(
                name,
                naming
                    .bindings
                    .values()
                    .map(|binding| binding.name.as_str()),
            )
        });
    NonLocalRead::Unresolved {
        suggestion: project_typo
            .or_else(|| typo_suggestion(db, QueryName::new(db, Name::new(db, name)))),
    }
}

/// An alias whose expansion reaches itself never becomes a type. It is reported at each
/// declaration on the cycle, including one no annotation uses; a use only compares like
/// `Unknown`, so the one mistake is reported once, where the fix goes. A definition named like
/// a built-in type conflicts with it, because lowering or the checker reads that name as the
/// built-in one.
fn type_definition_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let table = TypeDefinitions::of(db, file);
    let mut diagnostics = Vec::new();
    for (name, range) in type_declaration_sites(db, file) {
        if ANNOTATION_PRIMITIVES.contains(&name.as_str())
            || matches!(name.as_str(), "any" | "unknown" | "null")
            || FamilyResult::from_head(name).is_some()
            || NativeScalar::from_name(name).is_some()
            // The checker reads these standard-library types by name; a project's own `Result`
            // shadows the library's alias instead.
            || (matches!(name.as_str(), "List" | "Dict" | "Set" | "Expr") && is_ry_type(db, name))
        {
            // The site spans the whole definition, maybe over several `#:` lines; the name is
            // its first whole word with that spelling.
            let range = *range;
            let identifier = |c: char| c.is_alphanumeric() || c == '_' || c == '.';
            let written = file
                .text(db)
                .get(Range::<usize>::from(range))
                .and_then(|text| {
                    text.match_indices(name.as_str())
                        .map(|(start, _)| start)
                        .find(|&start| {
                            !text[..start].ends_with(identifier)
                                && !text[start + name.len()..].starts_with(identifier)
                        })
                });
            let range = written.map_or(range, |start| {
                TextRange::at(
                    range.start() + TextSize::from(start as u32),
                    TextSize::from(name.len() as u32),
                )
            });
            diagnostics.push(Diagnostic::new(
                range,
                Severity::Error,
                "annotation",
                format!(
                    "`{name}` is a built-in type, so this definition conflicts with it: annotations and checks read `{name}` as the built-in one. Give it another name"
                ),
            ));
            continue;
        }
        let interned = Name::new(db, name.as_str());
        let Some(definition) = table.get(db, interned) else {
            continue;
        };
        if !definition.alias {
            continue;
        }
        let mut expanding = FxHashSet::default();
        expanding.insert(interned);
        if alias_cycle_walk(db, table, definition.body, &mut expanding).as_deref()
            == Some(name.as_str())
        {
            diagnostics.push(Diagnostic::new(
                *range,
                Severity::Error,
                "annotation",
                // A cycle through a record or function is a recursive type, which a nominal
                // `@type` gives a name of its own; a bare alias chain is just a mistake.
                if matches!(definition.body.kind(db), TyKind::Named(..)) {
                    format!(
                        "the alias `{name}` expands back into itself, so it never stands for a type. Write a type in place of one alias on the cycle"
                    )
                } else {
                    format!(
                        "the alias `{name}` refers to itself, so its expansion never ends. A recursive type needs a name of its own: declare `{name}` as a `type` instead of an `alias`"
                    )
                },
            ));
        }
    }
    diagnostics
}

/// Without this, a misspelled type name would silently become an abstract nominal.
fn unknown_type_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let references: Vec<&(String, TextRange)> = file_annotation_references(db, file)
        .iter()
        .flat_map(|annotation| &annotation.nominal_references)
        .collect();
    if references.is_empty() {
        return Vec::new();
    }

    let definitions = TypeDefinitions::of(db, file);
    let stub_nominals = stubs(db).map(|library| &library.nominals);
    let is_known = |name: &str| {
        stub_nominals.is_some_and(|nominals| nominals.contains(name))
            || definitions.get(db, Name::new(db, name)).is_some()
    };
    let unknown: Vec<&(String, TextRange)> = references
        .into_iter()
        .filter(|(name, _)| !is_known(name))
        .collect();
    if unknown.is_empty() {
        return Vec::new();
    }

    // Only a miss pays for the whole vocabulary, which the suggestion ranks.
    let mut known: BTreeSet<String> = stub_nominals
        .map(|nominals| {
            nominals
                .iter()
                .map(|name| name.as_str().to_owned())
                .collect()
        })
        .unwrap_or_default();
    if let Some(files) = ProjectFiles::try_get(db) {
        for name in project_type_definitions(db, files).keys() {
            known.insert(name.text(db).to_owned());
        }
    }
    for definition in file_type_definitions(db, file) {
        known.insert(definition.name.text(db).to_owned());
    }
    unknown
        .into_iter()
        .map(|&(ref name, range)| {
            let suggestion = nearest_name(
                name,
                known
                    .iter()
                    .map(String::as_str)
                    .chain(ANNOTATION_PRIMITIVES.iter().copied()),
            )
            ;
            let hint = suggestion
                .as_ref()
                .map(|nearest| format!(". Did you mean `{nearest}`?"))
                .unwrap_or_default();
            let diagnostic = Diagnostic::new(range, Severity::Error, "annotation", format!(
                    "I do not know the type `{name}`. It is not a built-in type, a type defined with `type`, `alias`, `@type` or `@alias`, or a class from the standard-library stubs{hint}"
                ));
            match suggestion {
                Some(nearest) => {
                    diagnostic.with_fix(
                        Applicability::Unsafe,
                        format!("Change to `{nearest}`"),
                        range,
                        nearest,
                    )
                }
                None => diagnostic,
            }
        })
        .collect()
}

/// The depth and vector findings use the typing code so they vanish when typing is off.
fn annotation_rule_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    let definitions = TypeDefinitions::of(db, file);
    // Names declared more than once have no winning definition; the
    // duplicate-declaration error reports them instead.
    let ambiguous = ProjectFiles::try_get(db).map(|files| duplicate_type_map(db, files));
    let no_nominals = SymbolSet::default();
    let stub_nominals = stubs(db).map_or(&no_nominals, |library| &library.nominals);

    for annotation in file_annotation_references(db, file) {
        for (message, range) in &annotation.typing_errors {
            diagnostics.push(Diagnostic::new(
                *range,
                Severity::Error,
                "type-mismatch",
                message.clone(),
            ));
        }
        for (element, range) in &annotation.vector_elements {
            if vector_element_atomic(db, *element, definitions, stub_nominals) {
                continue;
            }
            let mut renderer = TypeRenderer::default();
            let rendered = renderer.render(db, *element);
            diagnostics.push(Diagnostic::new(*range, Severity::Error, "type-mismatch", format!(
                    "the element of a `[]` vector type must be an atomic type, found `{rendered}`. For a list of these, write `list[{rendered}]`"
                )));
        }
        // A bare reference to a generic must be applied, except under `@new`, which
        // infers its arguments through the representation check.
        let declared_arity = |name: &str| {
            definitions
                .get(db, Name::new(db, name))
                .map(|definition| definition.parameters.len())
                .or_else(|| stub_nominals.contains(name).then_some(0))
        };
        for (name, arguments, range) in &annotation.applied_references {
            let count = &arguments.len();
            let Some(arity) = declared_arity(name) else {
                continue;
            };
            if arity == 0 {
                diagnostics.push(Diagnostic::new(
                    *range,
                    Severity::Error,
                    "annotation",
                    format!("`{name}` is not a generic type. It takes no type arguments"),
                ));
            } else if arity != *count {
                diagnostics.push(Diagnostic::new(
                    *range,
                    Severity::Error,
                    "annotation",
                    format!(
                        "generic type `{name}` expects {arity} type {}, but found {count}",
                        plural(arity, "argument", "arguments"),
                    ),
                ));
            } else if let Some(definition) = definitions.get(db, Name::new(db, name)) {
                for (parameter, (argument, argument_range)) in
                    definition.parameters.iter().zip(arguments)
                {
                    let Some(table) = row_parameter_shape(db, definition.body, *parameter) else {
                        continue;
                    };
                    let fits = match argument.kind(db) {
                        TyKind::Rigid(_) | TyKind::Var(_) | TyKind::Unknown | TyKind::Any => true,
                        TyKind::NativeRecord(..) => !table,
                        TyKind::Frame(_, Some(_), _) => table,
                        _ => false,
                    };
                    if !fits {
                        let shape = if table {
                            "DataFrame{...}"
                        } else {
                            "Record{...}"
                        };
                        diagnostics.push(Diagnostic::new(
                            *argument_range,
                            Severity::Error,
                            "annotation",
                            format!(
                                "`{}` is a row in `{name}`, so its argument must be a type parameter or a `{shape}` type",
                                parameter.text(db),
                            ),
                        ));
                    }
                }
            }
        }
        for (name, range) in &annotation.nominal_references {
            if annotation
                .applied_references
                .iter()
                .any(|(_, _, applied)| applied == range)
            {
                continue;
            }
            if let Some((_, new_range)) = &annotation.new_nominal
                && new_range.contains_range(*range)
            {
                continue;
            }
            let Some(arity) = declared_arity(name) else {
                continue;
            };
            if arity > 0 {
                diagnostics.push(Diagnostic::new(
                    *range,
                    Severity::Error,
                    "annotation",
                    format!(
                        "generic type `{name}` expects {arity} type {}, but found 0",
                        plural(arity, "argument", "arguments"),
                    ),
                ));
            }
        }
        if let Some((name, range)) = &annotation.new_nominal
            && !ambiguous.is_some_and(|ambiguous| ambiguous.contains_key(name.text(db)))
            && definitions
                .get(db, *name)
                .is_some_and(|definition| definition.alias)
        {
            diagnostics.push(Diagnostic::new(
                *range,
                Severity::Error,
                "annotation",
                format!(
                    "`@new` requires a nominal type declared with `@type`, but `{}` is an alias",
                    name.text(db)
                ),
            ));
        }
    }
    diagnostics
}

/// Whether `parameter` closes a table (`true`) or a record (`false`) somewhere in `body`, or
/// `None` when it is never a row there.
fn row_parameter_shape<'db>(db: &'db dyn Db, body: Ty<'db>, parameter: Name<'db>) -> Option<bool> {
    let is_parameter = |row: &Option<Ty<'db>>| {
        row.is_some_and(|row| matches!(row.kind(db), TyKind::Rigid(name) if *name == parameter))
    };
    let mut seen = FxHashSet::default();
    let mut pending = vec![body];
    while let Some(ty) = pending.pop() {
        if !seen.insert(ty) {
            continue;
        }
        match ty.kind(db) {
            TyKind::NativeRecord(_, row) if is_parameter(row) => return Some(false),
            TyKind::Frame(_, _, row) if is_parameter(row) => return Some(true),
            _ => for_each_child_type(db, ty, &mut |child| pending.push(child)),
        }
    }
    None
}

/// What the vocabulary checks need from one annotation of the file.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
struct AnnotationReferences<'db> {
    typing_errors: Vec<(String, TextRange)>,
    // Sound: `TextRange` is plain offsets, so only the `'db` handles need retaining.
    #[salsa_value(unsafe(prove_safe_to_retain_manually))]
    vector_elements: Vec<(Ty<'db>, TextRange)>,
    #[salsa_value(unsafe(prove_safe_to_retain_manually))]
    applied_references: Vec<AppliedReference<'db>>,
    nominal_references: Vec<(String, TextRange)>,
    #[salsa_value(unsafe(prove_safe_to_retain_manually))]
    new_nominal: Option<(Name<'db>, TextRange)>,
}

/// Every annotation in the file lowered with file ranges (the `#:` blocks, and the inline
/// sites unless inline annotations are turned off), keeping only those that reference a
/// type or report a typing error. Memoized so that diagnostics never walk the tree again.
#[salsa::tracked(returns(ref))]
fn file_annotation_references<'db>(
    db: &'db dyn Db,
    file: SourceFile,
) -> Vec<AnnotationReferences<'db>> {
    let references = |annotation: &Annotation<'db>| AnnotationReferences {
        typing_errors: annotation.typing_errors.clone(),
        vector_elements: annotation.vector_elements.clone(),
        applied_references: annotation.applied_references.clone(),
        nominal_references: annotation.nominal_references.clone(),
        new_nominal: annotation
            .new_nominal
            .as_ref()
            .map(|(name, _, range)| (*name, *range)),
    };
    let mut collected: Vec<AnnotationReferences<'db>> = file_comment_annotations(db, file)
        .iter()
        .map(|(_, annotation)| references(annotation))
        .collect();
    let sites = file_syntax_sites(db, file);
    if sites.any(SiteRole::InlineSite) && inline_annotations_enabled(db) {
        let root = parse(db, file).syntax_node();
        collected.extend(
            sites
                .nodes(&root, SiteRole::InlineSite)
                .iter()
                .map(|site| references(&lower_inline_annotation(db, site))),
        );
    }
    collected.retain(|references| {
        !references.typing_errors.is_empty()
            || !references.vector_elements.is_empty()
            || !references.applied_references.is_empty()
            || !references.nominal_references.is_empty()
            || references.new_nominal.is_some()
    });
    collected
}

fn annotation_mismatch_diagnostic(
    file: SourceFile,
    range: TextRange,
    disagreement: impl std::fmt::Display,
    winner: &str,
    fix: Option<Fix>,
    comment_range: TextRange,
    related: &'static str,
) -> Diagnostic {
    Diagnostic {
        range,
        severity: Severity::Warning,
        code: "annotation-mismatch",
        message: format!("{disagreement}. {winner}; make the two agree, or delete one"),
        fix,
        related: vec![RelatedLocation {
            file,
            range: comment_range,
            message: Cow::Borrowed(related),
        }],
    }
}

/// A statement annotated both ways must say the same thing both ways. Slots are compared
/// one at a time (the value, each parameter, the rest parameter, the return), as types:
/// an alias and its expansion agree, and so do two orders of one union.
fn annotation_agreement_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let statements = agreement_candidates(db, file);
    let definitions_both_ways = definition_agreement_candidates(db, file);
    if statements.is_empty() && definitions_both_ways.is_empty() {
        return Vec::new();
    }
    let definitions = TypeDefinitions::of(db, file);
    let mut diagnostics = Vec::new();
    for candidate in statements.iter().chain(definitions_both_ways) {
        let pair = match candidate {
            AgreementCandidate::Finding(diagnostic) => {
                diagnostics.push(diagnostic.clone());
                continue;
            }
            AgreementCandidate::Definition(pair) => {
                if !same_type(db, pair.inline_compared, pair.comment_compared, definitions) {
                    diagnostics.push(annotation_mismatch_diagnostic(
                        file,
                        pair.range,
                        format_args!(
                            "the inline definition of `{}` says `{}`, but the `#:` comment says `{}`",
                            pair.name.text(db),
                            TypeRenderer::default().render(db, pair.inline),
                            TypeRenderer::default().render(db, pair.comment)
                        ),
                        "ry uses the inline definition",
                        comment_agreement_fix(db, file, pair.range, pair.comment_range),
                        pair.comment_range,
                        "the `#:` comment's type is here",
                    ));
                }
                continue;
            }
            AgreementCandidate::Slot(pair) => pair,
        };
        if same_type(db, pair.inline_compared, pair.comment_compared, definitions) {
            continue;
        }
        // Each side renders on its own, so its type parameters keep their written names.
        let inline_type = TypeRenderer::default().render(db, pair.inline);
        let comment_type = TypeRenderer::default().render(db, pair.comment);
        let disagreement = match &pair.slot {
            Slot::Value => format!(
                "this binding's inline annotation says `{inline_type}`, but its `#:` comment says `{comment_type}`"
            ),
            Slot::Parameter(name) => format!(
                "the inline annotation gives parameter `{}` the type `{inline_type}`, but the `#:` comment gives it `{comment_type}`",
                display_name(name)
            ),
            Slot::Rest => format!(
                "the inline annotation gives `...` the type `{inline_type}`, but the `#:` comment gives it `{comment_type}`"
            ),
            Slot::Return => format!(
                "the inline annotation says this function returns `{inline_type}`, but the `#:` comment says it returns `{comment_type}`"
            ),
        };
        let winner = match pair.governing {
            Some((side, directive)) => format!("ry applies the {side} `{directive}`"),
            None => "ry uses the inline type".to_owned(),
        };
        // Rewriting the comment keeps the program's meaning only while the inline type is
        // the one ry applies.
        // The inline function's type parameters are bound on the inline signature, so a
        // comment that copied one would name a type it never declares.
        let fix = (pair.governing.is_none() && !mentions_type_parameter(db, pair.inline))
            .then(|| comment_agreement_fix(db, file, pair.range, pair.comment_range))
            .flatten();
        diagnostics.push(annotation_mismatch_diagnostic(
            file,
            pair.range,
            disagreement,
            &winner,
            fix,
            pair.comment_range,
            "the `#:` comment's type is here",
        ));
    }
    diagnostics
}

/// A disagreement between a statement's inline annotation and its `#:` comment, found from
/// syntax alone. Memoized so that diagnostics never walk the tree again.
#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
enum AgreementCandidate<'db> {
    /// Compared as written (a type-parameter constraint, a definition's kind or arity), so
    /// this one is already a finding.
    Finding(Diagnostic),
    /// Slot types compare as types, which needs the project's declarations.
    Slot(SlotPair<'db>),
    /// So do the bodies of a type defined both ways.
    Definition(DefinitionPair<'db>),
}

/// Copies the inline type's spelling into the `#:` comment, which keeps what the code means
/// because ry types the statement by the inline annotation.
fn comment_agreement_fix(
    db: &dyn Db,
    file: SourceFile,
    inline: TextRange,
    comment: TextRange,
) -> Option<Fix> {
    let spelling = file.text(db).get(Range::<usize>::from(inline))?;
    // A comment is one line, so a type spread over several lines does not fit in it.
    if spelling.contains('\n') {
        return None;
    }
    Some(Fix {
        title: format!("Change the `#:` comment to `{spelling}`"),
        range: comment,
        replacement: spelling.to_owned(),
        applicability: Applicability::Safe,
    })
}

fn mentions_type_parameter(db: &dyn Db, ty: Ty<'_>) -> bool {
    if matches!(ty.kind(db), TyKind::Rigid(_)) {
        return true;
    }
    let mut found = false;
    for_each_child_type(db, ty, &mut |child| {
        found = found || mentions_type_parameter(db, child);
    });
    found
}

#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
struct DefinitionPair<'db> {
    name: Name<'db>,
    inline: Ty<'db>,
    comment: Ty<'db>,
    /// Both bodies with their type parameters renamed by position.
    inline_compared: Ty<'db>,
    comment_compared: Ty<'db>,
    range: TextRange,
    comment_range: TextRange,
}

#[derive(Debug, Clone, PartialEq, Eq, salsa::SalsaValue)]
struct SlotPair<'db> {
    slot: Slot,
    inline: Ty<'db>,
    comment: Ty<'db>,
    /// Both types with their type parameters renamed by position.
    inline_compared: Ty<'db>,
    comment_compared: Ty<'db>,
    /// The coercion directive that decides the type, and which annotation wrote it.
    governing: Option<(&'static str, &'static str)>,
    range: TextRange,
    comment_range: TextRange,
}

#[salsa::tracked(returns(ref))]
fn agreement_candidates<'db>(db: &'db dyn Db, file: SourceFile) -> Vec<AgreementCandidate<'db>> {
    let sites = file_syntax_sites(db, file);
    if !sites.any(SiteRole::InlineSite) || !inline_annotations_enabled(db) {
        return Vec::new();
    }
    let root = parse(db, file).syntax_node();
    let mut candidates = Vec::new();
    let mut parents: Vec<SyntaxNode> = Vec::new();
    for node in sites.nodes(&root, SiteRole::Annotation) {
        if let Some(parent) = node.parent()
            && !parents.contains(&parent)
        {
            parents.push(parent);
        }
    }
    for (comment, target) in parents.iter().flat_map(statement_annotations) {
        let AnnotationTarget::Attached(statement) = target else {
            continue;
        };
        let Some(site) = statement_inline_site(&statement) else {
            continue;
        };
        let signature = (site.kind() == SyntaxKind::FUNCTION_DEF).then_some(&site);
        let comment_slots = comment_slots(db, &comment, signature);
        let Some(lowered_comment) = comment_annotation(db, file, &comment) else {
            continue;
        };
        // Type parameters compare by position, so `<T>` and `<U>` over the same signature
        // agree; each binder's constraint is compared on its own.
        let comment_binders = lowered_comment
            .declared
            .as_ref()
            .map(|declared| declared.binders.clone())
            .unwrap_or_default();
        let inline_binders = lower_inline_annotation(db, &site)
            .declared
            .map(|declared| declared.binders)
            .unwrap_or_default();
        let binder_names =
            |binders: &[Binder<'db>]| binders.iter().map(|binder| binder.name).collect::<Vec<_>>();
        let comment_names = positional_binders(db, &binder_names(&comment_binders));
        let inline_names = positional_binders(db, &binder_names(&inline_binders));
        let binder_nodes = |node: &SyntaxNode| -> Vec<TextRange> {
            node.descendants()
                .filter(|binder| binder.kind() == SyntaxKind::TYPE_BINDER)
                .map(|binder| binder.text_range())
                .collect()
        };
        let comment_binder_ranges = binder_nodes(&comment);
        let inline_binder_ranges = (site.kind() == SyntaxKind::FUNCTION_DEF)
            .then(|| {
                site.children()
                    .find(|child| child.kind() == SyntaxKind::TYPE_BINDER_LIST)
                    .map(|list| binder_nodes(&list))
            })
            .flatten()
            .unwrap_or_default();
        for (index, (inline_binder, comment_binder)) in
            inline_binders.iter().zip(&comment_binders).enumerate()
        {
            let (Some(&inline_range), Some(&comment_range)) = (
                inline_binder_ranges.get(index),
                comment_binder_ranges.get(index),
            ) else {
                continue;
            };
            // Bounds compare with the binders renamed by position, like the signatures.
            let positional = |bound: Bound<'db>, names: &[(Name<'db>, Ty<'db>)]| match bound {
                Bound::Type(ty) => Bound::Type(substitute_rigid(db, ty, names)),
                bound => bound,
            };
            let inline_bound = positional(inline_binder.bound, &inline_names);
            let comment_bound = positional(comment_binder.bound, &comment_names);
            if inline_bound == comment_bound {
                continue;
            }
            let describe = |binder: &Binder<'db>| match binder.bound {
                Bound::Type(ty) => {
                    format!("the bound `{}`", TypeRenderer::default().render(db, ty))
                }
                Bound::Constraint(constraint) => match constraint.spelling() {
                    Some(spelling) => format!("`{spelling}`"),
                    None => "no constraint".to_owned(),
                },
            };
            candidates.push(AgreementCandidate::Finding(annotation_mismatch_diagnostic(
                file,
                inline_range,
                format_args!(
                    "the inline annotation gives this type parameter {}, but the `#:` comment gives it {}",
                    describe(inline_binder),
                    describe(comment_binder)
                ),
                "ry uses the inline one",
                None,
                comment_range,
                "the `#:` comment's type parameter is here",
            )));
        }
        // A coercion governs wherever it is written, the inline one first.
        let coercion = |annotation: &Annotation| {
            if annotation.trusted {
                Some("@trust")
            } else if annotation.if_unknown {
                Some("@if-unknown")
            } else if annotation.new_nominal.is_some() {
                Some("@new")
            } else {
                None
            }
        };
        let governing = match coercion(&lower_inline_annotation(db, &site)) {
            Some(directive) => Some(("inline annotation's", directive)),
            None => coercion(lowered_comment).map(|directive| ("comment's", directive)),
        };
        for inline in inline_slots(db, &site) {
            let Some(written) = comment_slots.iter().find(|slot| slot.slot == inline.slot) else {
                continue;
            };
            let inline_compared = substitute_rigid(db, inline.ty, &inline_names);
            let comment_compared = substitute_rigid(db, written.ty, &comment_names);
            if inline_compared == comment_compared {
                continue;
            }
            candidates.push(AgreementCandidate::Slot(SlotPair {
                slot: inline.slot,
                inline: inline.ty,
                comment: written.ty,
                inline_compared,
                comment_compared,
                governing,
                range: inline.range,
                comment_range: written.range,
            }));
        }
    }
    candidates
}

/// A type defined both ways (a `#:` block directly above an inline definition of the same
/// name) must be the same definition both ways: the same kind, the same type parameters
/// with the same constraints, and the same body once type parameters pair by position.
/// Memoized for the same reason as [`agreement_candidates`].
#[salsa::tracked(returns(ref))]
fn definition_agreement_candidates<'db>(
    db: &'db dyn Db,
    file: SourceFile,
) -> Vec<AgreementCandidate<'db>> {
    let root = parse(db, file).syntax_node();
    let pairs: Vec<(SyntaxNode, SyntaxNode)> = root
        .children()
        .filter(|node| node.kind() == SyntaxKind::TYPE_DEFINITION)
        .filter_map(|node| paired_comment_definition(&node).map(|comment| (node, comment)))
        .collect();
    if pairs.is_empty() || !inline_annotations_enabled(db) {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    for (inline_node, comment) in pairs {
        let inline = lower_inline_annotation(db, &inline_node);
        let Some(lowered_comment) = comment_annotation(db, file, &comment) else {
            continue;
        };
        if !inline.errors.is_empty() || !lowered_comment.errors.is_empty() {
            continue;
        }
        let Some(inline_definition) = inline.definitions.first() else {
            continue;
        };
        let Some((comment_definition, &comment_site)) = lowered_comment
            .definitions
            .iter()
            .zip(&lowered_comment.definition_sites)
            .find(|(definition, _)| definition.name == inline_definition.name)
        else {
            continue;
        };
        let Some(directive) = comment
            .children()
            .find(|child| child.text_range() == comment_site)
        else {
            continue;
        };
        let name = inline_definition.name.text(db);
        let child_of = |node: &SyntaxNode, kind: SyntaxKind| {
            node.children().find(|child| child.kind() == kind)
        };
        let body_of = |node: &SyntaxNode| {
            node.children().find(|child| {
                is_type_kind(child.kind()) && child.kind() != SyntaxKind::TYPE_BINDER_LIST
            })
        };
        let mut push = |range: TextRange,
                        disagreement: String,
                        related_range: TextRange,
                        related: &'static str| {
            candidates.push(AgreementCandidate::Finding(annotation_mismatch_diagnostic(
                file,
                range,
                disagreement,
                "ry uses the inline definition",
                None,
                related_range,
                related,
            )));
        };
        let name_range = child_of(&inline_node, SyntaxKind::NAME)
            .map_or(inline_node.text_range(), |node| node.text_range());
        let (inline_keyword, comment_keyword) = (
            definition_keyword(inline_definition),
            definition_keyword(comment_definition),
        );
        if inline_keyword != comment_keyword {
            let inline_kind = match inline_keyword {
                "alias" => "an alias",
                "opaque" => "an opaque type",
                _ => "a nominal type",
            };
            let comment_directive = format!("@{comment_keyword}");
            push(
                name_range,
                format!(
                    "the inline definition makes `{name}` {inline_kind}, but the `#:` comment declares it with `{comment_directive}`"
                ),
                directive.text_range(),
                "the `#:` comment's definition is here",
            );
            continue;
        }
        let inline_binders = child_of(&inline_node, SyntaxKind::TYPE_BINDER_LIST);
        let comment_binders = child_of(&directive, SyntaxKind::TYPE_BINDER_LIST);
        let (inline_count, comment_count) = (
            inline_definition.parameters.len(),
            comment_definition.parameters.len(),
        );
        if inline_count != comment_count {
            push(
                inline_binders
                    .as_ref()
                    .map_or(name_range, |list| list.text_range()),
                format!(
                    "the inline definition gives `{name}` {inline_count} type {}, but the `#:` comment gives it {comment_count}",
                    plural(inline_count, "parameter", "parameters")
                ),
                comment_binders
                    .as_ref()
                    .map_or(directive.text_range(), |list| list.text_range()),
                "the `#:` comment's type parameters are here",
            );
            continue;
        }
        let constraints = |list: &Option<SyntaxNode>| -> Vec<(String, TextRange)> {
            list.iter()
                .flat_map(|list| list.children())
                .filter(|binder| binder.kind() == SyntaxKind::TYPE_BINDER)
                .map(|binder| {
                    let spelling = binder
                        .children()
                        .filter(|word| word.kind() == SyntaxKind::NAME)
                        .skip(1)
                        .map(|word| node_text(&word).into_owned())
                        .collect::<Vec<_>>()
                        .join(" ");
                    (spelling, binder.text_range())
                })
                .collect()
        };
        let describe = |spelling: &str| {
            if spelling.is_empty() {
                "no constraint".to_owned()
            } else {
                format!("`{spelling}`")
            }
        };
        for ((inline_spelling, inline_range), (comment_spelling, comment_range)) in
            constraints(&inline_binders)
                .iter()
                .zip(&constraints(&comment_binders))
        {
            if inline_spelling != comment_spelling {
                push(
                    *inline_range,
                    format!(
                        "the inline definition gives this type parameter {}, but the `#:` comment gives it {}",
                        describe(inline_spelling),
                        describe(comment_spelling)
                    ),
                    *comment_range,
                    "the `#:` comment's type parameter is here",
                );
            }
        }
        let [inline_body, comment_body] =
            [inline_definition, comment_definition].map(|definition| {
                substitute_rigid(
                    db,
                    definition.body,
                    &positional_binders(db, &definition.parameters),
                )
            });
        if inline_body != comment_body
            && let (Some(inline_type), Some(comment_type)) =
                (body_of(&inline_node), body_of(&directive))
        {
            candidates.push(AgreementCandidate::Definition(DefinitionPair {
                name: inline_definition.name,
                inline: inline_definition.body,
                comment: comment_definition.body,
                inline_compared: inline_body,
                comment_compared: comment_body,
                range: inline_type.text_range(),
                comment_range: comment_type.text_range(),
            }));
        }
    }
    candidates
}

/// Renames type parameters by position, so two signatures that differ only in what
/// they call their type parameters compare equal.
fn positional_binders<'db>(db: &'db dyn Db, names: &[Name<'db>]) -> Vec<(Name<'db>, Ty<'db>)> {
    names
        .iter()
        .enumerate()
        .map(|(index, name)| {
            (
                *name,
                Ty::new(db, TyKind::Rigid(Name::new(db, format!("#{index}")))),
            )
        })
        .collect()
}

/// Equal once aliases are expanded and union members are put in one order.
fn same_type<'db>(
    db: &'db dyn Db,
    left: Ty<'db>,
    right: Ty<'db>,
    definitions: TypeDefinitions<'db>,
) -> bool {
    left == right
        || canonical_type(db, left, definitions, 0) == canonical_type(db, right, definitions, 0)
}

fn canonical_type<'db>(
    db: &'db dyn Db,
    ty: Ty<'db>,
    definitions: TypeDefinitions<'db>,
    depth: usize,
) -> Ty<'db> {
    // An alias cycle is reported elsewhere; past this depth the type is compared as written.
    if depth > 64 {
        return ty;
    }
    match ty.kind(db) {
        TyKind::Named(name, arguments) => {
            if let Some(definition) = definitions
                .get(db, *name)
                .filter(|definition| definition.alias)
            {
                let expanded = apply_definition(db, definition, arguments);
                return canonical_type(db, expanded, definitions, depth + 1);
            }
        }
        TyKind::Union(members) => {
            let mut members: Vec<(String, Ty<'db>)> = members
                .iter()
                .map(|&member| {
                    let member = canonical_type(db, member, definitions, depth + 1);
                    (TypeRenderer::default().render(db, member), member)
                })
                .collect();
            members.sort_by(|left, right| left.0.cmp(&right.0));
            return union_of(db, members.into_iter().map(|(_, member)| member));
        }
        _ => {}
    }
    map_child_types(db, ty, &mut |child| {
        canonical_type(db, child, definitions, depth + 1)
    })
}

/// Whether an annotation names a type the vocabulary lacks or writes `X[]` over an element that
/// is not atomic. Both are reported here, so the checker drops such an annotation's payload
/// rather than check code against a type the author did not mean.
pub(crate) fn annotation_misuses_vocabulary<'db>(
    db: &'db dyn Db,
    annotation: &Annotation<'db>,
    definitions: TypeDefinitions<'db>,
    stub_nominals: &SymbolSet,
) -> bool {
    annotation.nominal_references.iter().any(|(name, _)| {
        !stub_nominals.contains(name.as_str()) && definitions.get(db, Name::new(db, name)).is_none()
    }) || annotation
        .vector_elements
        .iter()
        .any(|(element, _)| !vector_element_atomic(db, *element, definitions, stub_nominals))
}

/// Rigid binders count (their use adds the atomic bound); nominals never do, and
/// undeclared names stay silent because the unknown-type error reports them.
fn vector_element_atomic<'db>(
    db: &'db dyn Db,
    element: Ty<'db>,
    definitions: TypeDefinitions<'db>,
    stub_nominals: &SymbolSet,
) -> bool {
    let mut expanding: Vec<String> = Vec::new();
    let mut current = element;
    loop {
        return match current.kind(db) {
            TyKind::Scalar(_) | TyKind::Rigid(_) | TyKind::Unknown | TyKind::Any => true,
            TyKind::Named(interned, _) => {
                let name = interned.text(db);
                match definitions.get(db, *interned) {
                    Some(definition) if definition.alias => {
                        if expanding.iter().any(|seen| seen == name) {
                            return false;
                        }
                        expanding.push(name.to_owned());
                        current = definition.body;
                        continue;
                    }
                    Some(_) => false,
                    None => !stub_nominals.contains(interned.symbol()),
                }
            }
            _ => false,
        };
    }
}

/// The heads lowering resolves before the unknown-name check and before any type definition,
/// besides the ry scalars, the lower-case spellings and the family heads (`Promoted`,
/// `Subtracted`, `Compared`).
const ANNOTATION_PRIMITIVES: &[&str] = &[
    "Any",
    "Unknown",
    "NULL",
    "logical",
    "integer",
    "double",
    "complex",
    "character",
    "raw",
    "DataFrame",
    "LazyFrame",
    "GroupBy",
    "LazyGroupBy",
    "Record",
    "Tuple",
];

/// Each named definition with its name's range and its item's position in the file.
#[salsa::tracked(returns(ref))]
fn top_level_name_sites(db: &dyn Db, file: SourceFile) -> Vec<(String, TextRange, usize)> {
    let mut sites = Vec::new();
    for (index, span) in item_spans(db, file).iter().enumerate() {
        if !matches!(*span.item.kind(db), ItemKind::Function | ItemKind::Value) {
            continue;
        }
        let (Some(name), Some(range)) = (span.item.name(db), span.name_range) else {
            continue;
        };
        sites.push((name.as_str().to_owned(), range, index));
    }
    sites
}

/// Each site warns: per-site winner semantics make every earlier binding dead, unless code
/// that runs before the later binding reads the earlier value. Ranges are read only for files
/// involved in a duplication.
fn duplicate_binding_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    if *file.kind(db) != DocumentKind::Package {
        return Vec::new();
    }
    let mut diagnostics = Vec::new();
    for (name, defining_files) in crate::file_duplicate_definitions(db, file) {
        let name = *name;
        let mut sites: Vec<DefinitionSite> = Vec::new();
        let mut seen_files: Vec<SourceFile> = Vec::new();
        for &site_file in defining_files {
            if seen_files.contains(&site_file) {
                continue;
            }
            seen_files.push(site_file);
            for (site_name, range, item_index) in top_level_name_sites(db, site_file) {
                if *site_name == name {
                    sites.push(DefinitionSite {
                        file: site_file,
                        range: *range,
                        item_index: *item_index,
                    });
                }
            }
        }
        // `overwritten[i]`: the binding at site `i` is replaced before anything reads it.
        let overwritten: Vec<bool> = sites
            .windows(2)
            .map(|pair| !earlier_value_read(db, name, pair[0], pair[1]))
            .collect();
        for (index, site) in sites.iter().enumerate() {
            if site.file != file {
                continue;
            }
            let range = site.range;
            if index > 0 && overwritten[index - 1] {
                let DefinitionSite {
                    file: earlier_file,
                    range: earlier_range,
                    ..
                } = sites[index - 1];
                diagnostics.push(Diagnostic {
                    range,
                    severity: Severity::Warning,
                    code: "duplicate",
                    message: format!(
                        "top-level binding `{name}` overwrites an earlier top-level binding in this package"
                    ),
                    fix: None,
                    related: vec![RelatedLocation {
                        file: earlier_file,
                        range: earlier_range,
                        message: Cow::Borrowed("the earlier binding is here"),
                    }],
                });
            }
            if let Some(later) = sites.get(index + 1)
                && overwritten[index]
            {
                let DefinitionSite {
                    file: later_file,
                    range: later_range,
                    ..
                } = *later;
                diagnostics.push(Diagnostic {
                    range,
                    severity: Severity::Warning,
                    code: "duplicate",
                    message: format!(
                        "top-level binding `{name}` is overwritten by a later top-level binding in this package"
                    ),
                    fix: None,
                    related: vec![RelatedLocation {
                        file: later_file,
                        range: later_range,
                        message: Cow::Borrowed("the later binding is here"),
                    }],
                });
            }
        }
    }
    diagnostics
}

#[derive(Debug, Clone, Copy)]
struct DefinitionSite {
    file: SourceFile,
    range: TextRange,
    item_index: usize,
}

/// Whether top-level code that runs between two definitions of `name`, the later one's own
/// right-hand side included, reads the earlier value. Then both bindings are used: a script
/// temporary reassigned after use (`tmp <- 1; first <- tmp * 2; tmp <- 5`), an update that
/// reads the old value (`x <- c(x, 3)`), and a `setGeneric("f")` that turns the existing
/// function into the generic's default method. Reads inside function bodies run later and see only
/// the final binding, so they do not count. Files collated between the two are not scanned.
fn earlier_value_read(
    db: &dyn Db,
    name: Symbol,
    earlier: DefinitionSite,
    later: DefinitionSite,
) -> bool {
    let earlier_items = item_tree(db, earlier.file);
    let between: Vec<_> = if earlier.file == later.file {
        earlier_items
            .get(earlier.item_index + 1..=later.item_index)
            .unwrap_or_default()
            .to_vec()
    } else {
        let later_items = item_tree(db, later.file);
        earlier_items
            .get(earlier.item_index + 1..)
            .unwrap_or_default()
            .iter()
            .chain(later_items.get(..=later.item_index).unwrap_or_default())
            .copied()
            .collect()
    };
    between.into_iter().any(|item| {
        item_naming(db, item).as_ref().is_some_and(|naming| {
            naming.non_locals.iter().any(|(expression, read)| {
                *read == name && !naming.deferred_non_locals.contains(expression)
            }) || naming.quiet_reads.iter().any(|(expression, read)| {
                *read == name && !naming.extras().deferred_quiet_reads.contains(expression)
            })
            // A statement that also writes the name, such as a loop doing
            // `rownum <- rownum + 1`, reads the earlier value on the path before its own write.
            || naming.maybe_undefined.iter().any(|expression| {
                naming
                    .resolutions
                    .get(expression)
                    .and_then(|slot| naming.bindings.get(slot))
                    .is_some_and(|binding| {
                        binding.kind == BindingKind::TopLevel && binding.name == name
                    })
            })
        }) || generic_over_existing_function(db, item)
    })
}

/// `setGeneric("f")` without a `def` builds the generic from the existing function `f`, and
/// with one it makes `f` the default method unless `useAsDefault` names another.
fn generic_over_existing_function(db: &dyn Db, item: crate::Item<'_>) -> bool {
    let Some(module) = item_hir(db, item) else {
        return false;
    };
    let Some(root) = module.root else {
        return false;
    };
    let ExpressionKind::Call { callee, arguments } = module.kind(root) else {
        return false;
    };
    let callee_name = match module.kind(*callee) {
        ExpressionKind::NameRef(name) => Some(name.as_str()),
        ExpressionKind::Namespace {
            name: Some(name), ..
        } => Some(name.as_str()),
        _ => None,
    };
    if callee_name != Some("setGeneric") {
        return false;
    }
    let matched = crate::match_hir_arguments(
        module,
        &module[arguments],
        s4::SET_GENERIC_FORMALS,
        crate::MatchMode::Partial,
    );
    !(matched[1].is_some() && matched[7].is_some())
}

#[salsa::tracked(returns(ref))]
fn type_declaration_sites(db: &dyn Db, file: SourceFile) -> Vec<(String, TextRange)> {
    let mut sites: Vec<(String, TextRange)> = Vec::new();
    let declarations =
        file_syntax_sites(db, file).nodes(&parse(db, file).syntax_node(), SiteRole::Declaration);
    for node in declarations {
        let annotation = match node.kind() {
            SyntaxKind::ANNOTATION => match comment_annotation(db, file, &node) {
                Some(annotation) => annotation.clone(),
                None => continue,
            },
            SyntaxKind::TYPE_DEFINITION => {
                // A `#:` block spelling the same definition directly above is the same
                // declaration, so the inline site stands for both.
                if let Some(comment) = paired_comment_definition(&node) {
                    let comment_range = comment.text_range();
                    let name = lower_inline_annotation(db, &node)
                        .definitions
                        .first()
                        .map(|definition| definition.name.text(db).to_owned());
                    sites.retain(|(site_name, range)| {
                        Some(site_name) != name.as_ref() || !comment_range.contains_range(*range)
                    });
                }
                lower_inline_annotation(db, &node)
            }
            _ => continue,
        };
        for (definition, range) in annotation
            .definitions
            .iter()
            .zip(annotation.definition_sites.iter())
        {
            sites.push((definition.name.text(db).to_owned(), *range));
        }
    }
    sites
}

/// Range-free for the same firewall as [`top_level_binding_names`].
#[salsa::tracked(returns(ref))]
fn type_declaration_names(db: &dyn Db, file: SourceFile) -> Vec<String> {
    type_declaration_sites(db, file)
        .iter()
        .map(|(name, _)| name.clone())
        .collect()
}

#[salsa::tracked(returns(ref))]
fn duplicate_type_map(db: &dyn Db, files: ProjectFiles) -> FxHashMap<String, Vec<SourceFile>> {
    let mut sites: FxHashMap<String, Vec<SourceFile>> = FxHashMap::default();
    for &project_file in files.files(db) {
        if *project_file.kind(db) != DocumentKind::Package {
            continue;
        }
        for name in type_declaration_names(db, project_file) {
            sites.entry(name.clone()).or_default().push(project_file);
        }
    }
    sites.retain(|_, files| files.len() >= 2);
    sites
}

/// `@type` and `@alias` share one namespace: project-global for package files,
/// file-local for scripts, hence the separate walks.
fn duplicate_type_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    if *file.kind(db) != DocumentKind::Package {
        return script_duplicate_type_diagnostics(db, file);
    }
    let Some(files) = ProjectFiles::try_get(db) else {
        return Vec::new();
    };
    let map = duplicate_type_map(db, files);
    if map.is_empty() {
        return Vec::new();
    }
    let mut own_duplicated: Vec<&str> = Vec::new();
    for name in type_declaration_names(db, file) {
        if map.contains_key(name) && !own_duplicated.contains(&name.as_str()) {
            own_duplicated.push(name);
        }
    }
    let mut diagnostics = Vec::new();
    for name in own_duplicated {
        let mut sites: Vec<(SourceFile, TextRange)> = Vec::new();
        let mut seen_files: Vec<SourceFile> = Vec::new();
        for &site_file in &map[name] {
            if seen_files.contains(&site_file) {
                continue;
            }
            seen_files.push(site_file);
            for (site_name, range) in type_declaration_sites(db, site_file) {
                if *site_name == name {
                    sites.push((site_file, *range));
                }
            }
        }
        for (index, &(site_file, range)) in sites.iter().enumerate() {
            if site_file != file {
                continue;
            }
            let (neighbour_file, neighbour_range) = if index > 0 {
                sites[index - 1]
            } else {
                sites[index + 1]
            };
            diagnostics.push(Diagnostic {
                range,
                severity: Severity::Error,
                code: "annotation",
                message: format!(
                    "the type name `{name}` is defined more than once. Type definitions, whether written `type`, `alias`, `@type` or `@alias`, share one namespace across the project"
                ),
                fix: None,
                related: vec![RelatedLocation {
                    file: neighbour_file,
                    range: neighbour_range,
                    message: Cow::Borrowed("another definition of this name is here"),
                }],
            });
        }
    }
    diagnostics
}

fn script_duplicate_type_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let sites = type_declaration_sites(db, file);
    let mut diagnostics = Vec::new();
    for (index, (name, range)) in sites.iter().enumerate() {
        let Some((_, neighbour_range)) = sites
            .iter()
            .enumerate()
            .filter(|(other, (other_name, _))| *other != index && other_name == name)
            .map(|(other, (_, other_range))| (other, *other_range))
            .min_by_key(|(other, _)| index.abs_diff(*other))
        else {
            continue;
        };
        diagnostics.push(Diagnostic {
            range: *range,
            severity: Severity::Error,
            code: "annotation",
            message: format!(
                "the type name `{name}` is defined more than once. Type definitions, whether written `type`, `alias`, `@type` or `@alias`, share one namespace, which for a script is this file"
            ),
            fix: None,
            related: vec![RelatedLocation {
                file,
                range: neighbour_range,
                message: Cow::Borrowed("another definition of this name is here"),
            }],
        });
    }
    diagnostics
}

/// `:::` reaches unexported names, so only `::` checks exports. No stub corpus
/// means no validation, and neither does a probe inside `try()`.
fn namespace_read_message(db: &dyn Db, read: &NamespaceRead) -> Option<String> {
    if read.probed {
        return None;
    }
    // A package's export set is not the names its sources bind (re-exports, S4 generics,
    // lazy-loaded data, `.onLoad` bindings), so its own reads are validated against `NAMESPACE`.
    if is_own_package(db, &read.package) {
        let name = read.name.as_ref()?;
        let query = QueryName::new(db, Name::new(db, name.as_str()));
        if read.internal || own_package_reaches(db, query)? {
            return None;
        }
        let package = &read.package;
        // A name the package binds is internal, so the fix is to export it, not to respell it.
        let defined = package_name(db, query).winner.is_some();
        // Only a finding reads the whole set, to suggest a spelling.
        let nearest = (!defined)
            .then(|| {
                let exported = own_qualified_names(db)?;
                nearest_name(name.as_str(), exported.iter().map(String::as_str))
            })
            .flatten();
        return Some(match nearest {
            Some(nearest) => {
                format!("`{name}` is not exported by `{package}`. Did you mean `{nearest}`?")
            }
            None if !defined => format!("`{name}` is not exported by `{package}`"),
            None => format!(
                "`{name}` is not exported by `{package}`, so this read fails once the package is installed. Export it in `NAMESPACE`, or write `{package}:::{name}`"
            ),
        });
    }
    match namespace_known(db, &read.package)? {
        // A declared dependency without stubs is real, just undescribed.
        false if declared_dependency(db, &read.package) => None,
        // A shipped package the project neither declares nor attaches is real too: `pkg::name`
        // loads it without attaching it, so a script may use it that way alone. Its name is
        // still checked against the shipped export list, without activating the namespace for
        // bare names.
        false if CONDITIONAL_NAMESPACES.contains(&read.package.as_str()) => {
            let name = read.name.as_ref()?;
            (!read.internal && dormant_namespace_exports(db, &read.package, name) == Some(false))
                .then(|| format!("`{name}` is not exported by `{}`", read.package))
        }
        false => Some(format!("unknown package namespace `{}`", read.package)),
        true => {
            let name = read.name.as_ref()?;
            if !read.internal && !namespace_exports(db, &read.package, name) {
                // `ry` is the other namespace ry ships, so `ry::List.map` is the likely slip.
                let hint = if read.package == "ry" && namespace_exports(db, STANDARD_LIBRARY, name)
                {
                    format!(". It is in ry's standard library: write `{STANDARD_LIBRARY}::{name}`")
                } else {
                    String::new()
                };
                Some(format!(
                    "`{name}` is not exported by `{}`{hint}",
                    read.package
                ))
            } else {
                None
            }
        }
    }
}

/// Names the file's items create in the global environment as a side effect (see
/// `ItemNaming::super_globals`), so reads of them resolve.
#[salsa::tracked(returns(ref))]
pub(crate) fn super_globals(db: &dyn Db, file: SourceFile) -> BTreeSet<Symbol> {
    let mut names = BTreeSet::new();
    for &item in item_tree(db, file) {
        if let Some(naming) = item_naming(db, item) {
            names.extend(naming.extras().super_globals.iter().copied());
        }
    }
    names
}

/// Names declared via top-level `globalVariables(...)`, the escape hatch for
/// NSE. Only direct top-level calls with literal strings are recognized.
#[salsa::tracked(returns(ref))]
pub(crate) fn file_global_variable_declarations(db: &dyn Db, file: SourceFile) -> BTreeSet<String> {
    use crate::hir::LiteralKind;
    let mut declared = BTreeSet::new();
    // Every file of the project is asked, so the common answer must not cost a tree walk.
    if !file.text(db).contains("globalVariables") {
        return declared;
    }
    for &item in item_tree(db, file) {
        // Lowering every item of the project to find a handful of calls would dominate a
        // single file's check, so the name is matched on the syntax first.
        let spelled = *item.kind(db) == ItemKind::Statement
            && item_syntax(db, item).is_some_and(|syntax| {
                syntax
                    .syntax_node()
                    .descendants_with_tokens()
                    .filter_map(|element| element.into_token())
                    .any(|token| token.text().trim_matches('`') == "globalVariables")
            });
        if !spelled {
            continue;
        }
        let Some(module) = item_hir(db, item) else {
            continue;
        };
        let Some(root) = module.root else {
            continue;
        };
        let ExpressionKind::Call { callee, arguments } = module.kind(root) else {
            continue;
        };
        let is_global_variables = match module.kind(*callee) {
            ExpressionKind::NameRef(name) => name == "globalVariables",
            ExpressionKind::Namespace { package, name, .. } => {
                package.as_deref() == Some("utils") && name.as_deref() == Some("globalVariables")
            }
            _ => false,
        };
        if !is_global_variables {
            continue;
        }
        let Some(first) = module[arguments]
            .first()
            .and_then(|argument| argument.value)
        else {
            continue;
        };
        let mut collect = |id| {
            if let ExpressionKind::Literal(LiteralKind::String(value)) = module.kind(id)
                && !module[value].is_empty()
            {
                declared.insert(module[value].to_string());
            }
        };
        match module.kind(first) {
            ExpressionKind::Call {
                callee: inner,
                arguments: entries,
            } if matches!(
                module.kind(*inner),
                ExpressionKind::NameRef(name) if name == "c"
            ) =>
            {
                for entry in &module[entries] {
                    if let Some(value) = entry.value {
                        collect(value);
                    }
                }
            }
            _ => {
                collect(first);
            }
        }
    }
    declared
}

/// Unioned once per project so the per-read guard is a single lookup.
#[salsa::tracked(returns(ref))]
fn project_global_variable_declarations(db: &dyn Db, files: ProjectFiles) -> BTreeSet<String> {
    let mut declared = BTreeSet::new();
    for &file in files.files(db).iter() {
        declared.extend(file_global_variable_declarations(db, file).iter().cloned());
    }
    declared
}

/// R6 injects these into every method's environment at construction, so they
/// resolve nowhere lexically.
const R6_INJECTED_BINDINGS: [&str; 3] = ["self", "private", "super"];

/// `UseMethod`, `NextMethod` and group-generic dispatch bind these in the method's frame, and
/// any function can be a method, so a read inside a function body may see them.
const DISPATCH_VARIABLES: [&str; 6] = [
    ".Generic",
    ".Method",
    ".Class",
    ".Group",
    ".GenericCallEnv",
    ".GenericDefEnv",
];

/// Purely syntactic: a local binding shadowing `R6Class` is not honored.
#[salsa::tracked]
fn file_defines_r6_class(db: &dyn Db, file: SourceFile) -> bool {
    item_spans(db, file).iter().any(|span| {
        item_hir(db, span.item).as_ref().is_some_and(|module| {
            module.kinds().iter().any(|kind| {
                let ExpressionKind::Call { callee, .. } = kind else {
                    return false;
                };
                match module.kind(*callee) {
                    ExpressionKind::NameRef(name) => name == "R6Class",
                    ExpressionKind::Namespace { name, .. } => name.as_deref() == Some("R6Class"),
                    _ => false,
                }
            })
        })
    })
}

/// `R CMD check`'s S3 generic/method consistency rule, for a package function `generic.class`
/// whose generic is the package's own function that calls `UseMethod("generic")`. Dispatch
/// passes the call's arguments on as they were matched to the generic, so the method must take
/// the generic's arguments, in the generic's order up to the first `...`.
fn s3_method_finding<'db>(
    db: &'db dyn Db,
    item: Item<'db>,
    module: &hir::Module,
) -> Option<(TextRange, String)> {
    if *item.file(db).kind(db) != DocumentKind::Package {
        return None;
    }
    let method = item.name(db)?;
    let ExpressionKind::Assign { target, value, .. } = *module.kind(module.root?) else {
        return None;
    };
    let ExpressionKind::Function { parameters, .. } = *module.kind(value) else {
        return None;
    };
    let registered = registered_generic(db, QueryName::new(db, Name::new(db, method)))
        .as_deref()
        .map(Symbol::new)
        .and_then(|generic| Some((generic, s3_generic_parameters(db, generic)?)));
    let (generic, generic_parameters) = registered.or_else(|| {
        method
            .as_str()
            .match_indices('.')
            .rev()
            .filter(|&(dot, _)| dot > 0 && dot + 1 < method.as_str().len())
            .find_map(|(dot, _)| {
                let generic = Symbol::new(&method.as_str()[..dot]);
                // A package that registers its methods registers them all, so an unregistered
                // `generic.suffix` is an ordinary function, such as a deprecated `mpfr.is.0`.
                let query = QueryName::new(db, Name::new(db, generic));
                if registered_methods(db, query)
                    .as_ref()
                    .is_some_and(|registered| !registered.contains(method.as_str()))
                {
                    return None;
                }
                let parameters = s3_generic_parameters(db, generic)?;
                Some((generic, parameters))
            })
    })?;
    let method_parameters = &module[parameters];
    let mut generic_names: &[Symbol] = &generic_parameters;
    let mut method_names: Vec<Symbol> = method_parameters
        .iter()
        .map(|parameter| parameter.name)
        .collect();
    let mut skipped = 0;
    // A formula method may call its first argument `formula`.
    if method.as_str().ends_with(".formula") && !method_names.is_empty() {
        if generic_names.first().is_some_and(|name| *name != "...") {
            generic_names = &generic_names[1..];
        }
        method_names.remove(0);
        skipped = 1;
    }
    let dots = |names: &[Symbol]| names.iter().position(|name| *name == "...");
    let generic_dots = dots(generic_names);
    let method_dots = dots(&method_names);
    let positional = generic_dots
        .unwrap_or(generic_names.len())
        .min(method_dots.unwrap_or(usize::MAX));
    let parameter_range = |index: usize| method_parameters[index + skipped].range;
    let name_range = module.range(target);
    for (index, expected) in generic_names[..positional].iter().enumerate() {
        match method_names.get(index) {
            Some(found) if found == expected => {}
            Some(found) => {
                return Some((
                    parameter_range(index),
                    format!(
                        "this method of `{generic}` takes `{found}` where the generic takes `{expected}`, so a call that passes `{expected}` by name fails for this class. Rename it to `{expected}`"
                    ),
                ));
            }
            None => {
                return Some((
                    name_range,
                    format!(
                        "this method of `{generic}` has no `{expected}` parameter, which the generic takes, so a call that passes `{expected}` fails for this class. Add `{expected}`"
                    ),
                ));
            }
        }
    }
    if method_dots.is_none()
        && let Some(missing) = generic_names
            .iter()
            .find(|name| !method_names.contains(name))
    {
        return Some((
            name_range,
            match missing.as_str() {
                "..." => format!(
                    "this method of `{generic}` has no `...` parameter, which the generic takes, so a call that passes an extra argument fails for this class. Add `...`"
                ),
                _ => format!(
                    "this method of `{generic}` has no `{missing}` parameter, which the generic takes, so a call that passes `{missing}` fails for this class. Add `{missing}` or `...`"
                ),
            },
        ));
    }
    if generic_dots.is_none()
        && let Some(index) = method_names
            .iter()
            .position(|name| *name != "..." && !generic_names.contains(name))
    {
        return Some((
            parameter_range(index),
            format!(
                "this method of `{generic}` takes `{}`, which the generic does not, and the generic has no `...` to pass it on, so no call through `{generic}` can supply it. Add `{}` or `...` to the generic",
                method_names[index], method_names[index]
            ),
        ));
    }
    None
}

/// The formals of the package's own S3 generic `generic`: a function whose body calls
/// `UseMethod("generic")`.
fn s3_generic_parameters(db: &dyn Db, generic: Symbol) -> Option<Vec<Symbol>> {
    let winner = package_name(db, QueryName::new(db, Name::new(db, generic))).winner?;
    if !*reads_use_method(db, winner) {
        return None;
    }
    let module = item_hir(db, winner).as_ref()?;
    let ExpressionKind::Assign { value, .. } = *module.kind(module.root?) else {
        return None;
    };
    let ExpressionKind::Function { parameters, .. } = *module.kind(value) else {
        return None;
    };
    let dispatches = module.expression_ids().any(|expression| {
        let ExpressionKind::Call { callee, arguments } = module.kind(expression) else {
            return false;
        };
        matches!(module.kind(*callee), ExpressionKind::NameRef(name) if name == "UseMethod")
            && module[arguments]
                .first()
                .and_then(|argument| argument.value)
                .and_then(|value| s4::string(module, value))
                == Some(generic)
    });
    dispatches.then(|| {
        module[parameters]
            .iter()
            .map(|parameter| parameter.name)
            .collect()
    })
}

fn display_name(name: &str) -> String {
    let mut characters = name.chars();
    let syntactic = matches!(characters.next(), Some(first) if first.is_alphabetic() || first == '.')
        && characters.all(|c| c.is_alphanumeric() || c == '.' || c == '_')
        && !(name.starts_with('.') && name[1..].chars().next().is_some_and(|c| c.is_ascii_digit()));
    if syntactic {
        name.to_owned()
    } else {
        format!("`{name}`")
    }
}

/// A per-name firewall over the project-wide definition maps: a new definition elsewhere
/// re-runs this, but a reading file re-checks only when its suggestion changes.
#[salsa::tracked(returns(clone))]
fn project_typo_suggestion<'db>(
    db: &'db dyn Db,
    files: ProjectFiles,
    name: Name<'db>,
    tests: bool,
) -> Option<String> {
    let text = name.text(db);
    let characters = text.chars().count();
    let test_names = tests
        .then(|| crate::test_definitions(db, files).keys())
        .into_iter()
        .flatten();
    // The scan reruns whenever any file adds a name, so it filters on the interned length
    // and reads only the spellings that could be within budget.
    nearest_name(
        text,
        crate::package_definitions(db, files)
            .keys()
            .chain(test_names)
            .filter(|candidate| candidate.characters().abs_diff(characters) <= 2)
            .map(|candidate| candidate.as_str()),
    )
}

/// Memoized per name: the scan over the whole stub corpus is the expensive part.
#[salsa::tracked(returns(clone))]
fn typo_suggestion<'db>(db: &'db dyn Db, name: QueryName<'db>) -> Option<String> {
    let library = stubs(db)?;
    let text = name.name(db).text(db);
    nearest_name(
        text,
        library
            .schemes
            .keys()
            .chain(library.known_exports.iter())
            .filter(|candidate| !outside_prelude(db, library, candidate))
            .map(Symbol::as_str),
    )
    .or_else(|| size_function(text))
}

/// The modules of ry's standard library, whose functions are spelled `Module.function`.
pub(crate) const STANDARD_MODULES: [&str; 6] = ["List", "Str", "Num", "Result", "Dict", "Set"];

/// R spells a size `length` or `nchar`, which no small edit turns into the standard library's
/// `List.len` or `Str.count_utf8_bytes`.
fn size_function(name: &str) -> Option<String> {
    let (module, member) = name.split_once('.')?;
    const SIZE_WORDS: [&str; 4] = ["length", "nchar", "size", "len"];
    let size_like =
        SIZE_WORDS.contains(&member) || nearest_name(member, SIZE_WORDS.into_iter()).is_some();
    if !size_like {
        return None;
    }
    match module {
        "Str" => Some("Str.count_utf8_bytes".to_owned()),
        "List" | "Dict" | "Set" => Some(format!("{module}.len")),
        _ => None,
    }
}

/// An R list never becomes a ry record or tuple, so a mismatch between them names the literal
/// that builds one.
fn native_literal_for_r_list<'db>(
    db: &'db dyn Db,
    expected: Ty<'db>,
    found: Ty<'db>,
) -> Option<String> {
    if !matches!(
        found.kind(db),
        TyKind::List(_) | TyKind::NamedList(_) | TyKind::Tuple(_) | TyKind::Record(_)
    ) {
        return None;
    }
    let (kind, parts) = match expected.kind(db) {
        TyKind::NativeRecord(fields, _) if !fields.is_empty() => (
            "record",
            fields
                .iter()
                .map(|field| format!("{} = ...", display_name(field.name.text(db))))
                .collect::<Vec<_>>(),
        ),
        TyKind::NativeTuple(items) if !items.is_empty() => {
            ("tuple", items.iter().map(|_| "...".to_owned()).collect())
        }
        _ => return None,
    };
    let trailing = if parts.len() == 1 { "," } else { "" };
    Some(format!(
        ". An R list never becomes a {kind}: write a {kind} literal, `({}{trailing})`",
        parts.join(", ")
    ))
}

/// `list(a = 1, b = 2)` where a record or tuple goes becomes the literal `(a = 1, b = 2)`; one
/// item takes a trailing comma, or the parentheses only group it.
fn native_literal_fix(
    db: &dyn Db,
    text: &str,
    range: TextRange,
    kind: &TypeErrorKind<'_>,
) -> Option<(String, TextRange, String)> {
    let TypeErrorKind::Mismatch { expected, found } = kind else {
        return None;
    };
    // The call's own names decide which literal it becomes, so it must already be the kind and
    // size the expected type wants.
    let items = match (found.kind(db), expected.kind(db)) {
        (TyKind::Tuple(items), TyKind::NativeTuple(expected)) if items.len() == expected.len() => {
            items.len()
        }
        (TyKind::Record(fields), TyKind::NativeRecord(expected, _))
            if fields.len() == expected.len() =>
        {
            fields.len()
        }
        _ => return None,
    };
    if items == 0 {
        return None;
    }
    let covered = text.get(usize::from(range.start())..usize::from(range.end()))?;
    let inner = covered.strip_prefix("list(")?.strip_suffix(')')?;
    let trailing = if items == 1 && !inner.trim_end().ends_with(',') {
        ","
    } else {
        ""
    };
    Some((
        "Write a literal in place of `list(...)`".to_owned(),
        range,
        format!("({inner}{trailing})"),
    ))
}

/// A misspelled parameter, field, or column is spelled somewhere inside the error's range, which
/// may cover a whole call or subset. The fix replaces that spelling only when it occurs exactly
/// once as a whole name, so it never guesses between two places.
fn misspelling_fix(
    text: &str,
    range: TextRange,
    kind: &TypeErrorKind<'_>,
) -> Option<(String, TextRange, String)> {
    let (wrong, nearest) = match kind {
        TypeErrorKind::NamedArgumentMismatch {
            argument,
            suggestion: Some(nearest),
            duplicate: false,
            ..
        } => (argument, nearest),
        TypeErrorKind::FieldDoesNotExist {
            field,
            suggestion: Some(nearest),
            ..
        } => (field, nearest),
        TypeErrorKind::ColumnDoesNotExist {
            column,
            suggestion: Some(nearest),
            ..
        } => (column, nearest),
        _ => return None,
    };
    let start = usize::from(range.start());
    let covered = text.get(start..usize::from(range.end()))?;
    let is_name_character =
        |character: char| character.is_alphanumeric() || matches!(character, '.' | '_');
    let mut whole_names = covered.match_indices(wrong.as_str()).filter(|(at, _)| {
        !covered[..*at].ends_with(is_name_character)
            && !covered[at + wrong.len()..].starts_with(is_name_character)
    });
    let (at, _) = whole_names.next()?;
    if whole_names.next().is_some() {
        return None;
    }
    // Inside quotes or backticks the bare spelling is what belongs there.
    let quoted = covered[..at].ends_with(['"', '\'', '`']);
    let replacement = if quoted || is_syntactic_name(nearest) {
        nearest.clone()
    } else {
        format!("`{nearest}`")
    };
    let at = TextSize::try_from(start + at).ok()?;
    Some((
        format!("Change to `{nearest}`"),
        TextRange::at(at, TextSize::of(wrong.as_str())),
        replacement,
    ))
}

/// Offers the suggested spelling as the fix for a misspelled name that the diagnostic's range
/// covers exactly. A non-syntactic suggestion is written in backticks so the edit still parses.
fn with_name_fix(diagnostic: Diagnostic, suggestion: Option<&str>) -> Diagnostic {
    let Some(nearest) = suggestion else {
        return diagnostic;
    };
    let replacement = if is_syntactic_name(nearest) {
        nearest.to_owned()
    } else {
        format!("`{nearest}`")
    };
    let range = diagnostic.range;
    diagnostic.with_fix(
        Applicability::Unsafe,
        format!("Change to `{nearest}`"),
        range,
        replacement,
    )
}

/// Ties break lexicographically for determinism. The budget is deliberately
/// tight (a wrong guess is worse than none); transposition counts as one edit
/// so `lenght` still finds `length`.
pub(crate) fn nearest_name<'a>(
    name: &str,
    candidates: impl Iterator<Item = &'a str>,
) -> Option<String> {
    let name_characters: Vec<char> = name.chars().collect();
    if name_characters.len() < 2 {
        return None;
    }
    // A standard-library name such as `Str.split` is usually the start of a longer one
    // (`Str.split_on`), which is farther away by edit distance than an unrelated base function.
    let candidates: Vec<&str> = candidates.collect();
    if name
        .split_once('.')
        .is_some_and(|(module, _)| STANDARD_MODULES.contains(&module))
    {
        let completion = candidates
            .iter()
            .filter(|candidate| candidate.len() > name.len() && candidate.starts_with(name))
            .min_by_key(|candidate| (candidate.len(), **candidate));
        if let Some(candidate) = completion {
            return Some((*candidate).to_owned());
        }
    }
    // A short name is one substitution away from many unrelated names (`df` and `dt`), so it
    // gets a suggestion only when exactly one candidate is the name with one character
    // inserted, as `name` is for `nam` and `nme`.
    if name_characters.len() < 4 {
        let mut extensions = candidates.iter().filter(|candidate| {
            let mut characters = candidate.chars();
            candidate.chars().count() == name_characters.len() + 1
                && name_characters
                    .iter()
                    .all(|wanted| characters.any(|character| character == *wanted))
        });
        let first = extensions.next()?;
        return extensions.next().is_none().then(|| (*first).to_owned());
    }
    let candidates = candidates.into_iter();
    let budget = if name_characters.len() >= 8 { 2 } else { 1 };
    let mut candidate_characters: Vec<char> = Vec::new();
    let mut previous: Vec<usize> = Vec::new();
    let mut current: Vec<usize> = Vec::new();
    let mut best: Option<(usize, &str)> = None;
    for candidate in candidates {
        // Most candidates fail on length alone, and counting is cheaper than collecting.
        if candidate == name || candidate.chars().count().abs_diff(name_characters.len()) > budget {
            continue;
        }
        candidate_characters.clear();
        candidate_characters.extend(candidate.chars());
        let Some(distance) = edit_distance_within(
            &name_characters,
            &candidate_characters,
            budget,
            &mut previous,
            &mut current,
        ) else {
            continue;
        };
        best = match best {
            Some((best_distance, best_name))
                if (best_distance, best_name) <= (distance, candidate) =>
            {
                Some((best_distance, best_name))
            }
            _ => Some((distance, candidate)),
        };
    }
    best.map(|(_, candidate)| candidate.to_owned())
}

/// Optimal string alignment distance, or `None` past `budget`. The caller lends
/// the DP rows so a scan allocates nothing per candidate.
fn edit_distance_within(
    left: &[char],
    right: &[char],
    budget: usize,
    previous: &mut Vec<usize>,
    current: &mut Vec<usize>,
) -> Option<usize> {
    if left.len().abs_diff(right.len()) > budget {
        return None;
    }
    // Transposition reads the row two above, hence a third buffer.
    let mut before_previous: Vec<usize> = Vec::new();
    previous.clear();
    previous.extend(0..=right.len());
    current.clear();
    current.resize(right.len() + 1, 0);
    for (row, left_character) in left.iter().enumerate() {
        current[0] = row + 1;
        let mut row_minimum = current[0];
        for (column, right_character) in right.iter().enumerate() {
            let substitution = previous[column] + usize::from(left_character != right_character);
            let mut best = substitution
                .min(previous[column + 1] + 1)
                .min(current[column] + 1);
            if row > 0
                && column > 0
                && Some(left_character) == right.get(column - 1)
                && left.get(row - 1) == Some(right_character)
                && let Some(&transposed) = before_previous.get(column - 1)
            {
                best = best.min(transposed + 1);
            }
            current[column + 1] = best;
            row_minimum = row_minimum.min(best);
        }
        if row_minimum > budget {
            return None;
        }
        mem::swap(&mut before_previous, previous);
        mem::swap(previous, current);
        current.clear();
        current.resize(right.len() + 1, 0);
    }
    (previous[right.len()] <= budget).then_some(previous[right.len()])
}

/// A script's top level is one frame run in order, so the unused check spans
/// items. A read inside a nested function keeps every write to the name live.
fn script_unused_bindings(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    // A sourced file's bindings land in the sourcing frame, which reads them.
    if ProjectFiles::try_get(db).is_some_and(|files| *crate::file_is_sourced(db, files, file)) {
        return Vec::new();
    }
    let error_ranges = file_error_ranges(db, file);
    struct Definer {
        item_index: usize,
        name: Symbol,
        range: TextRange,
        used: bool,
        /// Rebinds only on some runs, so it does not end earlier definers' liveness.
        conditional: bool,
    }
    let mut definers: Vec<Definer> = Vec::new();
    let mut reads: Vec<(usize, Symbol, bool)> = Vec::new();
    for (index, span) in item_spans(db, file).iter().enumerate() {
        let item = span.item;
        let offset = span.range.start();
        let Some(naming) = item_naming(db, item) else {
            continue;
        };
        let item_name = matches!(*item.kind(db), ItemKind::Function | ItemKind::Value)
            .then(|| item.name(db))
            .flatten();
        let broken = |range: TextRange| {
            error_ranges
                .iter()
                .any(|error| error.start() <= range.end() && range.start() <= error.end())
        };
        if let Some(name) = item_name
            && let Some(module) = item_hir(db, item)
            && let Some(root) = module.root
            && let Some(name_range) = span.name_range
        {
            let root_range = module.range(root);
            let statement_range = root_range + offset;
            // The finding goes on the name, but a syntax error anywhere in the statement
            // suppresses it.
            if !broken(statement_range) {
                definers.push(Definer {
                    item_index: index,
                    name: Symbol::new(&name),
                    range: name_range,
                    used: false,
                    conditional: false,
                });
            }
        }
        let column_updates = &naming.extras().column_updates;
        for (slot, binding) in naming.bindings.iter() {
            // `f[, y := v]` updates the table in place, which is never a dead store.
            if binding.kind != BindingKind::TopLevel
                || item_name.as_deref() == Some(binding.name.as_str())
                || column_updates.values().any(|updated| updated == slot)
            {
                continue;
            }
            let range = binding.range + offset;
            if !broken(range) {
                definers.push(Definer {
                    item_index: index,
                    name: binding.name,
                    range,
                    // A read within the item itself already keeps it alive.
                    used: naming.used_top_level_names.contains(&binding.name),
                    conditional: true,
                });
            }
        }
        for (expression, name) in &naming.non_locals {
            let deferred = naming.deferred_non_locals.contains(expression);
            reads.push((index, *name, deferred));
        }
        // Quiet reads are never reported unresolved, but at run time they fall back to
        // enclosing bindings, so they keep definers alive.
        for (expression, name) in &naming.quiet_reads {
            let deferred = naming.extras().deferred_quiet_reads.contains(expression);
            reads.push((index, *name, deferred));
        }
        // R resolves `%op%` when the expression runs and helper operators are used
        // project-wide, so operator reads count as deferred.
        for name in &naming.extras().quiet_operator_reads {
            reads.push((index, *name, true));
        }
        // A loop's first iteration reads the earlier binding of its carried variable, and a
        // function's path that leaves a local unassigned reads the top-level one when it runs.
        for expression in &naming.maybe_undefined {
            let Some(slot) = naming.resolutions.get(expression) else {
                continue;
            };
            let Some(binding) = naming.bindings.get(slot) else {
                continue;
            };
            reads.push((index, binding.name, binding.kind != BindingKind::TopLevel));
        }
    }
    for (read_index, name, deferred) in &reads {
        if *deferred {
            // The function may run any time after the frame exists, so every write is live.
            for definer in definers.iter_mut().filter(|d| d.name == *name) {
                definer.used = true;
            }
        } else {
            // Continue past conditional definers: they rebind only on some runs.
            for definer in definers
                .iter_mut()
                .rev()
                .filter(|d| d.name == *name && d.item_index < *read_index)
            {
                definer.used = true;
                if !definer.conditional {
                    break;
                }
            }
        }
    }
    // S3 methods are reached by dispatch, not by a read of their name.
    let generics = crate::s3_generics(db, file);
    definers
        .into_iter()
        .filter(|definer| {
            !definer.used
                && !definer.name.starts_with('.')
                && !definer.name.starts_with('_')
                && !crate::is_s3_method_name(db, &definer.name, &generics)
        })
        .map(|definer| {
            Diagnostic::new(
                definer.range,
                Severity::Warning,
                "unused",
                format!("`{}` is assigned but never used", definer.name),
            )
        })
        .collect()
}

/// The edit that applies a native blocker's rewrite. A hoisted call goes into a new variable on a
/// line of its own above the statement, and above the statement's `#:` lines, which annotate
/// the line below them. `taken` collects the item's variable names on first use, and then the
/// names earlier fixes chose, because one pass applies them together.
fn native_fix(
    text: &str,
    offset: TextSize,
    blocker: &NativeBlocker,
    module: &hir::Module,
    taken: &mut Option<FxHashSet<Symbol>>,
) -> Option<Fix> {
    let range = blocker.range + offset;
    let source = text.get(usize::from(range.start())..usize::from(range.end()))?;
    match blocker.fix? {
        NativeFix::Convert(conversion) => Some(Fix {
            title: format!("Convert with `{}.from_r`", conversion.module()),
            range,
            replacement: format!("{}.from_r({source})", conversion.module()),
            applicability: Applicability::Safe,
        }),
        NativeFix::Hoist { before, convert } => {
            let statement = usize::from(before.start() + offset);
            let line_start = text
                .get(..statement)?
                .rfind('\n')
                .map_or(0, |newline| newline + 1);
            let indentation = &text[line_start..statement];
            let (start, separator) = if indentation.chars().all(|c| c == ' ' || c == '\t') {
                let newline = if text[..line_start].ends_with("\r\n") {
                    "\r\n"
                } else {
                    "\n"
                };
                let mut start = statement;
                let mut line = line_start;
                while line > 0 {
                    let above = text[..line - 1]
                        .rfind('\n')
                        .map_or(0, |newline| newline + 1);
                    let content = &text[above..line];
                    if !content.trim().starts_with("#:") {
                        break;
                    }
                    start = above + (content.len() - content.trim_start().len());
                    line = above;
                }
                (start, format!("{newline}{indentation}"))
            } else {
                (statement, "; ".to_owned())
            };
            let computed = match convert {
                Some(conversion) => format!("{}.from_r({source})", conversion.module()),
                None => source.to_owned(),
            };
            let between = text.get(start..usize::from(range.start()))?;
            let taken = taken.get_or_insert_with(|| variable_names(module));
            let name = (1..)
                .map(|number| match number {
                    1 => Symbol::from("value"),
                    _ => Symbol::from(format!("value{number}").as_str()),
                })
                .find(|name| !taken.contains(name))?;
            taken.insert(name);
            Some(Fix {
                title: format!("Compute `{computed}` into `{name}` first"),
                range: TextRange::new(TextSize::try_from(start).ok()?, range.end()),
                replacement: format!("{name} <- {computed}{separator}{between}{name}"),
                applicability: Applicability::Unsafe,
            })
        }
    }
}

/// Every name an item reads or binds as a variable, which a new variable must not take.
fn variable_names(module: &hir::Module) -> FxHashSet<Symbol> {
    let mut names = FxHashSet::default();
    for kind in module.kinds() {
        match *kind {
            ExpressionKind::NameRef(name) => {
                names.insert(name);
            }
            ExpressionKind::Function { parameters, .. } => {
                names.extend(module[parameters].iter().map(|parameter| parameter.name));
            }
            ExpressionKind::For {
                variable: Some(variable),
                ..
            } => {
                names.insert(module.name(variable));
            }
            _ => {}
        }
    }
    names
}

/// Empty unless [`crate::file_is_strict`] holds, which is also the only case a check records
/// strict origins and native blockers for. An origin that is an assignment's value is phrased
/// against the assigned name.
#[salsa::tracked(returns(clone))]
pub fn strict_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    let mut diagnostics = Vec::new();
    if !crate::file_is_strict(db, file) {
        return diagnostics;
    }
    // An item a syntax error touches reports nothing here, as in the ordinary check: its
    // statement boundaries are a guess, so its types are too.
    let broken_ranges = file_error_ranges(db, file);
    let is_broken = |range: TextRange| {
        broken_ranges
            .iter()
            .any(|error| error.start() <= range.end() && range.start() <= error.end())
    };
    // Reads silenced by an unknowable export set are undetermined, which is what
    // strict mode reports.
    for (item_index, span) in item_spans(db, file).iter().enumerate() {
        if is_broken(span.range) {
            continue;
        }
        let item = span.item;
        let offset = span.range.start();
        let (Some(module), Some(naming)) = (item_hir(db, item), item_naming(db, item)) else {
            continue;
        };
        for (expression, name) in &naming.non_locals {
            if *non_local_read(db, file, item_index, *expression) != NonLocalRead::Tolerated {
                continue;
            }
            diagnostics.push(Diagnostic::new(module.range(*expression) + offset, Severity::Error, "strict", format!(
                    "strict mode: nothing this project can see defines `{}`. It is silent only because an attached package's exports are unknown. Declare the package with a `.Rtypes` stub to check it",
                    display_name(name)
                )));
        }
    }
    for span in item_spans(db, file) {
        if is_broken(span.range) {
            continue;
        }
        let item = span.item;
        let offset = span.range.start();
        let Some(check) = item_check(db, item) else {
            continue;
        };
        let text = file.text(db);
        let module = item_hir(db, item);
        let mut taken = None;
        for blocker in &check.native_blockers {
            let range = blocker.range + offset;
            let source = text
                .get(usize::from(range.start())..usize::from(range.end()))
                .unwrap_or_default();
            let severity = if blocker.kind.is_error() {
                Severity::Error
            } else {
                Severity::Warning
            };
            let mut diagnostic = Diagnostic::new(
                range,
                severity,
                blocker.kind.code(),
                blocker.kind.message(source),
            );
            if let Some(module) = &module {
                diagnostic.fix = native_fix(text, offset, blocker, module, &mut taken);
            }
            diagnostics.push(diagnostic);
        }
        if check.strict_origins.is_empty() {
            continue;
        }
        let Some(module) = item_hir(db, item) else {
            continue;
        };
        let mut assignment_targets = FxHashMap::default();
        for kind in module.kinds() {
            if let ExpressionKind::Assign { target, value, .. } = kind
                && let ExpressionKind::NameRef(name) = module.kind(*target)
            {
                assignment_targets.insert(*value, *name);
            }
        }
        let naming = item_naming(db, item);
        for origin in &check.strict_origins {
            // An unresolved `pkg::name` is already reported as unresolved, and that finding
            // names the fix; a second one saying its type is unknown adds nothing.
            if naming
                .as_ref()
                .and_then(|naming| naming.namespace_reads.get(&origin.expression))
                .is_some_and(|read| namespace_read_message(db, read).is_some())
            {
                continue;
            }
            // Loop-widened and recursive origins are about the named binding.
            let assignment_target = match &origin.kind {
                StrictOriginKind::LoopWidened(_)
                | StrictOriginKind::RecursiveUnknown(_)
                | StrictOriginKind::UntypedParameter(_)
                | StrictOriginKind::UnknownColumns { .. }
                | StrictOriginKind::UnlistedColumns { .. }
                | StrictOriginKind::UnknownColumnType(_)
                | StrictOriginKind::UncheckedAnnotation => None,
                _ => assignment_targets.get(&origin.expression),
            };
            let message = if let Some(name) = assignment_target {
                format!(
                    "strict mode: could not determine the type of `{name}`. Annotate it with `#: @if-unknown TYPE` to accept it unchecked"
                )
            } else {
                match &origin.kind {
                    StrictOriginKind::UncheckedAnnotation => {
                        "strict mode: this value's type is undetermined (`Unknown`), so its annotation checks nothing. Write the annotation as `@if-unknown TYPE` to accept the value unchecked"
                            .to_owned()
                    }
                    StrictOriginKind::UnsupportedConstruct => {
                        "strict mode: this expression has an undetermined type (`Unknown`)"
                            .to_owned()
                    }
                    StrictOriginKind::UndeterminedReference(name) => format!(
                        "strict mode: `{name}` has no declared type, so the code that uses it is not checked. Declare it in a `.Rtypes` stub, or annotate the result with `#: @if-unknown TYPE`"
                    ),
                    StrictOriginKind::LoopWidened(name) => format!(
                        "strict mode: could not determine the type of `{name}`, because it does not stabilize across loop iterations. Add a type annotation"
                    ),
                    StrictOriginKind::RecursiveUnknown(name) => format!(
                        "strict mode: could not determine the full type of `{name}`, because it is defined recursively. Add a type annotation"
                    ),
                    StrictOriginKind::UnknownColumns {
                        frame: Some(frame),
                        column,
                    } => format!(
                        "strict mode: the columns of `{frame}` are unknown, so the column names and types this query uses are not checked. Give `{frame}` a type that lists its columns, as in `{frame}: DataFrame{{{column}: TYPE}}`"
                    ),
                    StrictOriginKind::UnknownColumns {
                        frame: None,
                        column,
                    } => format!(
                        "strict mode: the columns of this frame are unknown, so the column names and types this query uses are not checked. Bind it to a name and list them, as in `#: @if-unknown DataFrame{{{column}: TYPE}}`"
                    ),
                    StrictOriginKind::UnlistedColumns {
                        source: Some((source, head)),
                        column,
                    } => format!(
                        "strict mode: the columns of `{source}` are unknown, so nothing checks them against the columns this type lists. Give `{source}` a type that lists its columns, as in `{source}: {head}{{{column}: TYPE}}`"
                    ),
                    StrictOriginKind::UnlistedColumns {
                        source: None,
                        column,
                    } => format!(
                        "strict mode: the columns of this frame are unknown, so nothing checks them against the columns this type lists. Bind it to a name and list them, as in `#: @if-unknown DataFrame{{{column}: TYPE}}`"
                    ),
                    StrictOriginKind::UnknownColumnType(column) => format!(
                        "strict mode: the type of the column `{column}` is unknown, so nothing checks it against the type this column is listed with. Write the expression that computes `{column}` in the call that adds it, bind it to a local name in the same function, or list the columns with `#: @if-unknown DataFrame{{{column}: TYPE}}`"
                    ),
                    StrictOriginKind::UntypedParameter(name) => format!(
                        "strict mode: parameter `{}` has no type. How the function uses it does not determine one, so any value is accepted unchecked. Annotate it, as in `{}: TYPE`",
                        display_name(name),
                        display_name(name)
                    ),
                }
            };
            diagnostics.push(Diagnostic::new(
                origin.range + offset,
                Severity::Error,
                "strict",
                message,
            ));
        }
    }
    diagnostics.extend(top_level_diagnostics(db, file));
    diagnostics.sort_by_key(|diagnostic| (diagnostic.range.start(), diagnostic.range.end()));
    diagnostics
}

/// A package file runs its top level at every load; scripts, tests and the console are where
/// code runs on purpose, so only `R/` files are judged. An item a syntax error touches is
/// skipped, because its statement boundaries are a guess.
pub fn top_level_diagnostics(db: &dyn Db, file: SourceFile) -> Vec<Diagnostic> {
    if *file.kind(db) != DocumentKind::Package {
        return Vec::new();
    }
    let broken_ranges = file_error_ranges(db, file);
    let mut diagnostics = Vec::new();
    for span in item_spans(db, file) {
        if broken_ranges
            .iter()
            .any(|error| error.start() <= span.range.end() && span.range.start() <= error.end())
        {
            continue;
        }
        if let TopLevel::Effect { range, effect } = item_top_level(db, span.item) {
            diagnostics.push(Diagnostic::new(
                *range + span.range.start(),
                Severity::Error,
                "strict",
                top_level_effect_message(effect),
            ));
        }
    }
    diagnostics
}

const TOP_LEVEL_RULE: &str = "A file in `R/` may only define things at its top level";
const TOP_LEVEL_HOMES: &str = "a function, `.onLoad`, or the script `ry run` starts";

fn top_level_effect_message(effect: &Effect) -> String {
    match effect {
        Effect::Call {
            callee,
            origin: CalleeOrigin::Project,
        } => format!(
            "strict mode: this calls `{callee}`, which is not declared pure, so it runs every time the package loads. {TOP_LEVEL_RULE}: move the call into {TOP_LEVEL_HOMES}, or mark `{callee}` `@pure` if calling it has no effect"
        ),
        Effect::Call {
            callee,
            origin: CalleeOrigin::Conditional,
        } => format!(
            "strict mode: this calls `{callee}`, which is defined inside a condition, so ry cannot tell which definition runs when the package loads. {TOP_LEVEL_RULE}: give `{callee}` one unconditional definition, or move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::Call {
            callee,
            origin: CalleeOrigin::Local,
        } => format!(
            "strict mode: this calls `{callee}`, a function defined inside `local()`, so it may run code every time the package loads. {TOP_LEVEL_RULE}: move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::Call {
            callee,
            origin: CalleeOrigin::Other,
        } => format!(
            "strict mode: this calls `{callee}`, which is not declared pure, so it runs every time the package loads. {TOP_LEVEL_RULE}: move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::Callback {
            caller,
            function: Some(function),
            origin: CalleeOrigin::Local,
        } => format!(
            "strict mode: `{caller}` calls `{function}` here, a function defined inside `local()` that may run code, every time the package loads. {TOP_LEVEL_RULE}: move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::Callback {
            caller,
            function: Some(function),
            origin: CalleeOrigin::Conditional,
        } => format!(
            "strict mode: `{caller}` calls `{function}` here, which is defined inside a condition, so ry cannot tell which definition runs when the package loads. {TOP_LEVEL_RULE}: give `{function}` one unconditional definition, or move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::Callback {
            caller,
            function: Some(function),
            origin: CalleeOrigin::Project,
        } => format!(
            "strict mode: `{caller}` calls `{function}` here, which is not declared pure, so it runs every time the package loads. {TOP_LEVEL_RULE}: move the call into {TOP_LEVEL_HOMES}, or mark `{function}` `@pure` if calling it has no effect"
        ),
        Effect::Callback {
            caller,
            function: Some(function),
            origin: CalleeOrigin::Other,
        } => format!(
            "strict mode: `{caller}` calls `{function}` here, which is not declared pure, so it runs every time the package loads. {TOP_LEVEL_RULE}: move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::Callback {
            caller,
            function: None,
            ..
        } => format!(
            "strict mode: `{caller}` calls a computed function here, so ry cannot tell whether loading the package runs code. {TOP_LEVEL_RULE}: pass a function literal or a named pure function, or move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::DynamicCall => format!(
            "strict mode: this calls a computed function, so ry cannot tell whether loading the package runs code. {TOP_LEVEL_RULE}: move the call into {TOP_LEVEL_HOMES}"
        ),
        Effect::Loop => format!(
            "strict mode: this loop runs every time the package loads. {TOP_LEVEL_RULE}: move it into {TOP_LEVEL_HOMES}, or compute the value inside `local()`"
        ),
        Effect::SuperAssignment => format!(
            "strict mode: `<<-` here assigns outside the package every time it loads. {TOP_LEVEL_RULE}: bind the name with `<-`, or move the assignment into {TOP_LEVEL_HOMES}"
        ),
        Effect::Replacement { target } => {
            let target = target
                .as_deref()
                .map_or_else(|| "a value".to_owned(), |name| format!("`{name}`"));
            format!(
                "strict mode: this changes {target} after its definition, every time the package loads. {TOP_LEVEL_RULE}: build the whole value where it is defined (`local()` can hold the steps), or move the change into {TOP_LEVEL_HOMES}"
            )
        }
        Effect::NestedAssignment { target } => {
            let target = target
                .as_deref()
                .map_or_else(|| "a name".to_owned(), |name| format!("`{name}`"));
            format!(
                "strict mode: this assignment binds {target} in the middle of an expression. {TOP_LEVEL_RULE}: give {target} its own top-level definition, or build the value inside `local()`"
            )
        }
    }
}

fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

fn render_type_error_message(db: &dyn Db, error: &TypeError<'_>) -> String {
    let mut renderer = TypeRenderer::default();
    match &error.kind {
        TypeErrorKind::Mismatch { expected, found }
            if let TyKind::Function(function) = expected.kind(db)
                && contains_inference_var(db, *expected)
                && !matches!(
                    found.kind(db),
                    TyKind::Function(_) | TyKind::Union(_) | TyKind::Var(_)
                ) =>
        {
            // A value that is no function where a callback goes: the callback's undecided types
            // would print as type variables the reader never wrote, so name only what is known.
            // A required parameter takes an argument whether it is positional or named.
            let required: Vec<Ty<'_>> = function
                .positional
                .iter()
                .copied()
                .chain(
                    function
                        .named
                        .iter()
                        .filter(|parameter| !parameter.optional)
                        .map(|parameter| parameter.ty),
                )
                .collect();
            let known_parameters = function.variadic.is_none()
                && !required.is_empty()
                && required
                    .iter()
                    .all(|&parameter| !contains_inference_var(db, parameter));
            let found = renderer.render(db, *found);
            if !known_parameters {
                return format!("expected a function, found `{found}`");
            }
            let parameters: Vec<String> = required
                .iter()
                .map(|&parameter| format!("`{}`", renderer.render(db, parameter)))
                .collect();
            format!(
                "expected a function that takes {}, found `{found}`",
                parameters.join(" and ")
            )
        }
        TypeErrorKind::Mismatch { expected, found } => {
            let mut message = format!(
                "expected `{}`, found `{}`",
                renderer.render(db, *expected),
                renderer.render(db, *found)
            );
            // An R vector never becomes a `List` implicitly, because the conversion checks
            // every item; say which call does it.
            if array_element(db, *expected).is_some() {
                match found.kind(db) {
                    TyKind::Scalar(_) | TyKind::Vector(_) | TyKind::NamedVector(_) => {
                        message.push_str(". Convert an R vector with `List.from_r()`");
                    }
                    TyKind::List(_) | TyKind::NamedList(_) | TyKind::Tuple(_) | TyKind::Record(_) => {
                        message.push_str(". Convert an R list with `List.from_r()`");
                    }
                    _ => {}
                }
            }
            if let Some(literal) = native_literal_for_r_list(db, *expected, *found) {
                message.push_str(&literal);
            }
            message
        }
        TypeErrorKind::AssignmentForRecord { field, expected } => format!(
            "expected `{}`, but `({field} = ...)` assigns to `{field}`, as it does in R. Write `({field} = ...,)` with a trailing comma to make a one-field record",
            renderer.render(db, *expected)
        ),
        TypeErrorKind::UnwrappedNominal { nominal, found } => {
            let name = match nominal.kind(db) {
                TyKind::Named(name, _) => name.text(db).to_owned(),
                _ => renderer.render(db, *nominal),
            };
            format!(
                "expected `{}`, found `{}`. The value has the right shape, but `{name}` is a nominal type, so only `@{name}(...)` or `#: @new {name}` creates one",
                renderer.render(db, *nominal),
                renderer.render(db, *found)
            )
        }
        TypeErrorKind::FunctionName { expected, name } => {
            let function = match name {
                Some(name) => format!("`{name}`, not `\"{name}\"`"),
                None => "the function, not its name".to_owned(),
            };
            // A callback's undecided types would print as variables the reader never wrote.
            let expected = match contains_inference_var(db, *expected) {
                true => "a function".to_owned(),
                false => format!("`{}`", renderer.render(db, *expected)),
            };
            format!(
                "expected {expected}, found a function's name. A function that takes ry values calls its callback directly and never looks a name up, so pass {function}"
            )
        }
        TypeErrorKind::UnnarrowedNull { expected, found } => format!(
            "expected `{}`, found `{}`. A test such as `!is.null()` narrows only a variable or one of its fields, so to rule out `NULL` here, assign this value to a variable and test that",
            renderer.render(db, *expected),
            renderer.render(db, *found)
        ),
        TypeErrorKind::MissingFormalRead { name } => format!(
            "reading `{name}` here would fail at run time: this branch runs only when `{name}` is missing, and it has no default"
        ),
        TypeErrorKind::TemplateDisagreesWithCallback {
            callback,
            returns,
            template,
        } => format!(
            "{callback} returns `{}`, but this `FUN.VALUE` asks for `{}`",
            renderer.render(db, *returns),
            renderer.render(db, *template)
        ),
        TypeErrorKind::NotAFunction { found } => {
            format!(
                "this has type `{}`, which is not a function, so it cannot be called",
                renderer.render(db, *found)
            )
        }
        TypeErrorKind::ArityMismatch { expected, found } => {
            if found < expected {
                // Only a function type without parameter names reaches here, so the missing
                // arguments are named by position.
                let missing = if expected - found == 1 {
                    format!("argument {expected} is missing")
                } else {
                    format!("arguments {} to {expected} are missing", found + 1)
                };
                format!(
                    "this call supplies {found} positional {}, but the function requires {expected}: {missing}",
                    plural(*found, "argument", "arguments"),
                )
            } else {
                format!(
                    "this call passes {found} positional {}, but the function only takes {expected}",
                    plural(*found, "argument", "arguments"),
                )
            }
        }
        TypeErrorKind::MissingArguments { names, misspelled } => {
            let quoted: Vec<String> = names.iter().map(|name| format!("`{name}`")).collect();
            let listed = and_list(&quoted);
            // A declared required parameter need not be read, so the reason is the
            // signature's, not the body's.
            let hint = misspelled
                .as_ref()
                .map(|(argument, nearest)| {
                    format!(
                        ". `{argument}` names no parameter, so it goes to `...`. Did you mean `{nearest}`?"
                    )
                })
                .unwrap_or_default();
            format!("this call leaves out {listed}, which the function requires{hint}")
        }
        TypeErrorKind::NamedArgumentMismatch {
            argument,
            duplicate,
            suggestion,
            expected_parameters,
        } => {
            if *duplicate {
                return format!(
                    "this call gives `{argument}` more than once. R matches each named parameter at most once"
                );
            }
            if let Some(nearest) = suggestion {
                return format!(
                    "this function has no parameter `{argument}`. Did you mean `{nearest}`?"
                );
            }
            if expected_parameters.is_empty() {
                format!("this function has no parameter `{argument}`. It has no named parameters")
            } else {
                format!(
                    "this function has no parameter `{argument}`. Its named {} {}",
                    plural(expected_parameters.len(), "parameter is", "parameters are"),
                    quoted_list(expected_parameters.iter().map(String::as_str)),
                )
            }
        }
        TypeErrorKind::MaybeNullCallee { found } => format!(
            "this may be `NULL` here (its type is `{}`), so calling it is not safe. Guard it with `is.null()`, or give it a function on every path, such as a function default for a parameter",
            renderer.render(db, *found)
        ),
        TypeErrorKind::KnownTypeUnderIfUnknown { found } => format!(
            "`@if-unknown` applies only where the type is unknown, and this is already `{}`. Drop the annotation, or use `#:` to check the type or `@trust` to override it",
            renderer.render(db, *found)
        ),
        TypeErrorKind::DestructureCount { names, items } => format!(
            "this pattern unpacks {names} {}, but the value has {items} {}, so `%<-%` stops with an error. Match the count, skip a position with `.`, or collect the rest with `...rest`",
            if *names == 1 { "value" } else { "values" },
            if *items == 1 { "item" } else { "items" }
        ),
        TypeErrorKind::AnnotationRequiredButDefaulted { name } => format!(
            "this annotation declares `{name}` as required, but the function gives it a default. Write `[{name}]` to declare it optional, or drop the default"
        ),
        TypeErrorKind::AnnotationParameterMismatch { name } => format!(
            "this annotation names a parameter `{name}`, but the function does not define one. An annotation parameter name must match the function's parameter name"
        ),
        TypeErrorKind::NullDefaultNotAdmitted { name, declared } => {
            let mut renderer = TypeRenderer::default();
            // Rendered as one union so a function member is parenthesized in the suggestion.
            let suggested = renderer.render(db, union_of(db, [*declared, null(db)]));
            let declared = renderer.render(db, *declared);
            format!(
                "`{name}` defaults to `NULL`, which its declared type `{declared}` does not admit. A caller who omits it leaves `NULL` in the body. Declare it `{suggested}` and narrow with `is.null()`"
            )
        }
        TypeErrorKind::ConstraintViolation { constraint, found } => {
            format_constraint_violation(db, &mut renderer, *constraint, *found)
        }
        TypeErrorKind::ContextualParameter {
            name,
            expected,
            passed,
            context,
        } => format!(
            "`{name}` is used as {} here, but {} `{}` for it",
            operand_description(*expected),
            match context {
                LambdaContext::Call => "the call passes this function",
                LambdaContext::Default => "the parameter this function is the default of declares",
            },
            renderer.render(db, *passed)
        ),
        TypeErrorKind::RecordShape { mismatch } => match mismatch.as_ref() {
            RecordMismatch::Field {
                path,
                expected,
                found,
            } => format!(
                "expected `{}` for field `{}`, found `{}`",
                renderer.render(db, *expected),
                path.join("."),
                renderer.render(db, *found)
            ),
            RecordMismatch::Missing { path, near } => match near {
                Some(near) => format!(
                    "expected a field `{}` here, and this list has `{near}` instead. Check the spelling",
                    path.join(".")
                ),
                None => format!(
                    "expected a field `{}` here, which this list does not have",
                    path.join(".")
                ),
            },
            RecordMismatch::Unexpected { path, near } => match near {
                Some(near) => format!(
                    "this list has a field `{}`, which is not expected here. Did you mean `{near}`?",
                    path.join(".")
                ),
                None => format!(
                    "this list has a field `{}`, which is not expected here",
                    path.join(".")
                ),
            },
        },
        TypeErrorKind::CallbackShape { mismatch } => match mismatch.as_ref() {
            FunctionMismatch::Parameter {
                name,
                passed,
                accepts,
                constraint,
            } => {
                let ry_number =
                    matches!(passed.kind(db), TyKind::Native(native) if native.is_number());
                let passed = renderer.render(db, *passed);
                let position = match name {
                    Some(name) => format!("its parameter `{name}`"),
                    None => "its parameter".to_owned(),
                };
                match constraint {
                    Some(constraint @ (Constraint::Numeric | Constraint::Arithmetic))
                        if ry_number =>
                    {
                        format!(
                            "this function is passed `{passed}`, but {position} is used as {}, which takes R's numbers only. To compute in ry numbers, declare the parameter `{passed}`",
                            constraint_description(*constraint)
                        )
                    }
                    Some(constraint) => format!(
                        "this function is passed `{passed}`, but {position} is used as {}",
                        constraint_description(*constraint)
                    ),
                    None => format!(
                        "this function is passed `{passed}`, but {position} accepts `{}`",
                        renderer.render(db, *accepts)
                    ),
                }
            }
            FunctionMismatch::Return {
                required,
                returns,
                constraint,
                required_constraint,
            } => {
                let required = renderer.render(db, *required);
                match (constraint, required_constraint) {
                    (Some(constraint), _) => format!(
                        "this function must return `{required}`, but its body produces {}",
                        constraint_description(*constraint)
                    ),
                    (None, Some(required_constraint)) => format!(
                        "this function must return {}, but it returns `{}`",
                        constraint_description(*required_constraint),
                        renderer.render(db, *returns)
                    ),
                    (None, None) => format!(
                        "this function must return `{required}`, but it returns `{}`",
                        renderer.render(db, *returns)
                    ),
                }
            }
            FunctionMismatch::Compared { expected, found } => format!(
                "this function compares `{}` with `{}` where it is called this way, and a ry value compares only with its own type",
                renderer.render(db, *found),
                renderer.render(db, *expected)
            ),
        },
        TypeErrorKind::NotAList { found } => {
            format!("expected a list, found `{}`", renderer.render(db, *found))
        }
        TypeErrorKind::TryNotResult { found } => format!(
            "`try` needs a result such as `:Ok(value) | :Err(error)`, but this is `{}`",
            renderer.render(db, *found)
        ),
        TypeErrorKind::TryOutsideFunction => "`try` returns an `:Err` early from the function around it, but this one is not inside a function. Use `match` to handle the error here".to_owned(),
        TypeErrorKind::RecordUpdateBase { found } => format!(
            "only a record can be updated with `..`, but this is `{}`",
            renderer.render(db, *found)
        ),
        TypeErrorKind::NotIterable { found } => format!(
            "this `for` sequence is `{}`, which cannot be iterated. Expected a vector or list",
            renderer.render(db, *found)
        ),
        TypeErrorKind::UnsupportedSubset { found } => {
            format!("`[` is not supported on `{}`", renderer.render(db, *found))
        }
        TypeErrorKind::BadVectorIndex { index } => format!(
            "a vector cannot be indexed by `{}`. Expected a numeric, logical, or character index",
            renderer.render(db, *index)
        ),
        TypeErrorKind::PositionDoesNotExist {
            position,
            container,
        } => format!(
            "position {position} does not exist in `{}`",
            renderer.render(db, *container)
        ),
        TypeErrorKind::PositionInOpenType { container } => format!(
            "a position cannot pick from `{}`, because the fields or columns of its row may come \
             before the listed ones. Read it by name",
            renderer.render(db, *container)
        ),
        TypeErrorKind::OpaqueOutsideHome { name, creating, .. } => {
            let name = name.text(db);
            if *creating {
                format!("`{name}` is opaque, so only the file that declares it can create one")
            } else {
                format!(
                    "`{name}` is opaque, so its representation is hidden outside the file that declares it. Use that file's functions instead"
                )
            }
        }
        TypeErrorKind::FieldDoesNotExist {
            suggestion,
            field,
            container,
        } => {
            let hint = suggestion
                .as_ref()
                .map(|nearest| format!(". Did you mean `{nearest}`?"))
                .unwrap_or_default();
            format!(
                "field `{field}` does not exist in `{}`{hint}",
                renderer.render(db, *container)
            )
        }
        TypeErrorKind::ColumnDoesNotExist {
            column,
            frame,
            columns,
            suggestion,
        } => {
            let subject = match frame {
                Some(frame) => format!("the frame `{frame}`"),
                None => "this frame".to_owned(),
            };
            let hint = match suggestion {
                Some(nearest) => format!(". Did you mean `{nearest}`?"),
                None if columns.is_empty() => ", which has no columns".to_owned(),
                None => format!(
                    ". Its columns are {}",
                    quoted_list(columns.iter().map(String::as_str))
                ),
            };
            format!("{subject} has no column `{column}`{hint}")
        }
        TypeErrorKind::BranchTypesDiffer {
            function,
            first,
            first_ty,
            second,
            second_ty,
        } => format!(
            "`{function}` needs `{first}` and `{second}` of one type, but `{first}` is `{}` and `{second}` is `{}`",
            renderer.render(db, *first_ty),
            renderer.render(db, *second_ty)
        ),
        TypeErrorKind::NamedPositional { argument, expected } => format!(
            "`{argument}` is read as a column, not as the table: a named argument here is a column, which must be `{}`. Pass the table first, without a name",
            renderer.render(db, *expected)
        ),
        TypeErrorKind::DuplicateColumn { column, verb } => match *verb {
            "rename" => format!("`rename` gives two columns the name `{column}`"),
            _ => format!("the frame already has a column `{column}`; pass another `name`"),
        },
        TypeErrorKind::UnsupportedCast { from, to } => format!(
            "`Expr.cast` cannot convert `{}` to `{to}`",
            renderer.render(db, *from)
        ),
        TypeErrorKind::InvalidDuration {
            text,
            part_of_day: true,
        } => format!(
            "`Expr.dt_offset_by` moves a `Date` by whole days, weeks, months or years, not \"{text}\""
        ),
        TypeErrorKind::InvalidDuration { text, .. } => format!(
            "`Expr.dt_offset_by` takes a duration such as \"1mo\" or \"-2d\", not \"{text}\""
        ),
        TypeErrorKind::NegativeSliceLength => "`Expr.str_slice` takes a `length` of 0 or more characters; count from the end with a negative `start` instead".to_owned(),
        TypeErrorKind::FilledTypesDiffer {
            function,
            first,
            second,
        } => format!(
            "`{function}` fills `{}` values only from values of the same type, not from `{}`",
            renderer.render(db, *first),
            renderer.render(db, *second)
        ),
        TypeErrorKind::NotAnAggregation { column } => format!(
            "`{column}` gives one value per row, but `agg` needs one value per group. Aggregate it, for example with `Expr.sum` or `Expr.first`"
        ),
        TypeErrorKind::HeadInsideExpression { column } => format!(
            "`Expr.head` gives several values of `{column}` per group, so `agg` accepts it only as a whole item. Compute the column first, as in `(Expr.col(\"{column}\") + 1) |> Expr.head(2L)`"
        ),
        TypeErrorKind::ExpressionOperand {
            operation,
            column,
            needs,
            found,
        } => {
            let needs = match needs {
                ExpressionNeeds::Numbers => "needs numbers",
                ExpressionNeeds::LogicalOrNumbers => "needs logical values or numbers",
                ExpressionNeeds::Logical => "needs a `logical` test",
                ExpressionNeeds::Text => "needs text",
                ExpressionNeeds::Temporal => "needs a `Date` or `POSIXct`",
                ExpressionNeeds::Summable => "needs numbers",
            };
            let subject = match column {
                Some(column) => format!("the column `{column}`"),
                None => "this operand".to_owned(),
            };
            format!(
                "`{operation}` {needs}, but {subject} is `{}`",
                renderer.render(db, *found)
            )
        }
        TypeErrorKind::ExpressionComparison {
            operator,
            left,
            right,
        } => format!(
            "`{operator}` compares `{}` with `{}`, text with a number, which almost always means the wrong column",
            renderer.render(db, *left),
            renderer.render(db, *right)
        ),
        TypeErrorKind::DateOperation {
            operator,
            left,
            right,
        } => format!(
            "`{operator}` is not defined between `{}` and `{}`. A date adds or subtracts a number of days and a date-time a number of seconds, subtracting two of the same kind gives the time between them, and each compares only with its own kind",
            renderer.render(db, *left),
            renderer.render(db, *right)
        ),
        TypeErrorKind::ColumnNameCount { names, columns } => format!(
            "this frame has {columns} {}, but {names} {} given",
            if *columns == 1 { "column" } else { "columns" },
            if *names == 1 { "name is" } else { "names are" }
        ),
        TypeErrorKind::StackedColumnTypesDiffer {
            column,
            first_ty,
            second_ty,
        } => format!(
            "column `{column}` is `{}` in one frame and `{}` in another, so the frames do not stack",
            renderer.render(db, *first_ty),
            renderer.render(db, *second_ty)
        ),
        TypeErrorKind::IncompatibleJoinColumns { condition, x, i } => format!(
            "the join condition `{condition}` compares `{}` with `{}`. A join matches numbers with numbers, strings with strings or factors, and logicals with logicals",
            renderer.render(db, *x),
            renderer.render(db, *i)
        ),
        TypeErrorKind::OrderedJoinOnText {
            condition,
            column,
            found,
        } => format!(
            "the join condition `{condition}` compares numbers, but `{column}` is `{}`. Only `==` joins strings",
            renderer.render(db, *found)
        ),
        TypeErrorKind::InSubsetColumn { column, inner } => {
            let inner = TypeError {
                range: error.range,
                kind: (**inner).clone(),
            };
            let message = render_type_error_message(db, &inner);
            format!(
                "{}, for the column `{column}` of `.SD`",
                message.trim_end_matches('.')
            )
        }
        TypeErrorKind::FoldStart { from_right, inner } => {
            let inner = TypeError {
                range: error.range,
                kind: (**inner).clone(),
            };
            let message = render_type_error_message(db, &inner);
            let end = match from_right {
                true => "last",
                false => "first",
            };
            format!(
                "{}. Without an `init`, `Reduce` starts the accumulator at the {end} element of `x`, so the step function must take it as its state",
                message.trim_end_matches('.')
            )
        }
        TypeErrorKind::RollingNonEquiJoin => {
            "a rolling join needs every join condition to be `==`".to_owned()
        }
        TypeErrorKind::LossyColumnWrite {
            column,
            column_ty,
            found,
        } => {
            let effect = match (
                column_element(db, *column_ty).kind(db),
                column_element(db, *found).kind(db),
            ) {
                (TyKind::Named(..), _) => {
                    "is read as a level's position rather than a label, and a number that is not one becomes `NA`"
                }
                (TyKind::Scalar(Atomic::Logical), TyKind::Scalar(Atomic::Character)) => {
                    "is parsed as `TRUE` or `FALSE`, and any other string becomes `NA`"
                }
                (_, TyKind::Scalar(Atomic::Character)) => {
                    "is parsed as a number, and a string that is not one becomes `NA`"
                }
                _ => "is truncated to an integer",
            };
            format!(
                "column `{column}` holds `{}`, so this `{}` value {effect}",
                renderer.render(db, *column_ty),
                renderer.render(db, *found)
            )
        }
        TypeErrorKind::BadRowIndex { found } => {
            let hint = if matches!(found.kind(db), TyKind::Frame(..)) {
                ". To join two frames, add `on =`"
            } else {
                ""
            };
            format!(
                "a frame's row index must be logical (a filter) or numeric (row positions), but this is `{}`{hint}",
                renderer.render(db, *found)
            )
        }
        TypeErrorKind::DollarOnAtomicVector { found } => format!(
            "R's `$` operator is invalid on atomic vectors, and this value is `{}`. Extract an element with `[[` instead",
            renderer.render(db, *found)
        ),
        TypeErrorKind::InvalidOperand { expected, found } => format!(
            "expected {}, found `{}`",
            operand_description(*expected),
            renderer.render(db, *found)
        ),
        TypeErrorKind::UnsupportedOperandPair {
            operator,
            left,
            right,
        } => format!(
            "`{operator}` is not defined between `{}` and `{}`",
            renderer.render(db, *left),
            renderer.render(db, *right)
        ),
        TypeErrorKind::NoMatchingOverload {
            name,
            candidates,
            first,
        } => {
            let mut message = format!(
                "no overload of `{name}` matches these arguments. I tried all {candidates} declared signatures"
            );
            if let Some(first) = first {
                message.push_str(&format!(
                    "; the first candidate fails with: {}",
                    render_type_error_message(db, first)
                ));
            }
            message
        }
        TypeErrorKind::InfiniteType {
            variable,
            container,
        } => format!(
            "I cannot construct an infinite type: {} occurs inside `{}`",
            renderer.render(db, *variable),
            renderer.render(db, *container)
        ),
        TypeErrorKind::PatternNeverMatches { found, hint } => {
            let mut message = format!(
                "this pattern can never match: the value is `{}`",
                renderer.render(db, *found)
            );
            if let Some(hint) = hint {
                message.push_str(&format!(". {hint}"));
            }
            message
        }
        TypeErrorKind::RangeOfI64 => "`:` builds an R vector from R numbers, and this value is a ry `I64`. Write `List.range(from, to)`, which gives a `List<I64>`".to_owned(),
        TypeErrorKind::NativeValueToR { function, kind } => {
            let (kind, conversion) = match kind {
                NativeValueKind::Record => ("record", "as.list"),
                NativeValueKind::Tuple => ("tuple", "as.list"),
                NativeValueKind::Tag => ("tag", "as.list"),
                NativeValueKind::Dict => ("dict", "as.list"),
                NativeValueKind::Set => ("set", "as.list"),
                NativeValueKind::I64 => ("`I64`", "Num.to_r"),
                NativeValueKind::List => ("`List`", "List.to_r"),
            };
            format!(
                "`{function}` is an R function, and this value is a ry {kind}, not an R object. Convert it with `{conversion}()` first"
            )
        }
        TypeErrorKind::FieldCannotBeAdded { field, container } => {
            if matches!(container.kind(db), TyKind::Environment(_)) {
                format!(
                    "`{field}` is not a binding of `{}`, whose type lists every binding it may hold. Add `{field}: TYPE` to the type to allow it",
                    renderer.render(db, *container)
                )
            } else {
                format!(
                    "field `{field}` does not exist in `{}`, and assigning to it cannot add it, because a record's fields are fixed",
                    renderer.render(db, *container)
                )
            }
        }
        TypeErrorKind::ArrayItemsDiffer { first, found } => format!(
            "this item is `{}`, but the list's first item is `{}`. A `List`'s items share one type and are never converted into each other",
            renderer.render(db, *found),
            renderer.render(db, *first)
        ),
        TypeErrorKind::ArrayItemType { found } => format!(
            "a `List` cannot hold `{}`. Its items are ry values: numbers such as `I64` and `F64`, `Bool`, `Str`, records, tuples, tags and other collections",
            renderer.render(db, *found)
        ),
        TypeErrorKind::ArrayOperands {
            operator,
            left,
            right,
        } => {
            let head = format!(
                "`{operator}` is not defined between `{}` and `{}`",
                renderer.render(db, *left),
                renderer.render(db, *right)
            );
            let is_r_vector = |ty: Ty<'_>| {
                matches!(
                    ty.kind(db),
                    TyKind::Vector(_) | TyKind::NamedVector(_) | TyKind::List(_)
                )
            };
            let reason = if is_r_vector(*left) || is_r_vector(*right) {
                "Convert the R vector with `List.from_r()` first"
            } else if left == right
                || array_element(db, *left) == Some(*right)
                || array_element(db, *right) == Some(*left)
            {
                match *operator {
                    "&" | "|" => "On lists it takes `Bool` items",
                    _ => "On lists it takes number items",
                }
            } else {
                "Both sides must have one item type, and number types are never converted into each other"
            };
            format!("{head}. {reason}")
        }
        TypeErrorKind::ArrayIndex { double, found } => {
            let rule = if *double {
                "`x[[i]]` on a `List` takes one position, an `I64`"
            } else {
                "`x[i]` on a `List` takes one index: a `List<I64>` of positions, or a `List<Bool>` mask"
            };
            match found {
                Some(found) => format!(
                    "{rule}, but this index is `{}`. A `List` has one dimension and no names",
                    renderer.render(db, *found)
                ),
                None => format!("{rule}. A `List` has one dimension and no names"),
            }
        }
        TypeErrorKind::ComparedOperands {
            expected,
            found,
            source,
        } => {
            let conversion = r_conversion(db, *found, *expected)
                .map(|conversion| format!(". Convert the R value with `{conversion}`"))
                .unwrap_or_default();
            let (found, expected) = (renderer.render(db, *found), renderer.render(db, *expected));
            let rule = "a ry value compares only with its own type";
            match source {
                ComparedFound::Argument => format!(
                    "the called function compares this `{found}` with `{expected}`, and {rule}{conversion}"
                ),
                ComparedFound::Default(name) => format!(
                    "this call leaves `{name}` to its default, a `{found}` that the called function compares with `{expected}`, and {rule}",
                    name = name.text(db)
                ),
                ComparedFound::Call => format!(
                    "this call compares `{found}` with `{expected}`, and {rule}{conversion}"
                ),
            }
        }
        TypeErrorKind::NumberOperands {
            operator,
            left,
            right: None,
            ..
        } => format!(
            "`{operator}` is not defined on `{}`. It takes a number",
            renderer.render(db, *left)
        ),
        TypeErrorKind::NumberOperands {
            operator,
            left,
            right: Some(right),
            r_side,
        } => {
            let head = format!(
                "`{operator}` is not defined between `{}` and `{}`",
                renderer.render(db, *left),
                renderer.render(db, *right)
            );
            let native = |ty: Ty<'_>| match ty.kind(db) {
                TyKind::Native(native) => Some(*native),
                _ => None,
            };
            let equality = matches!(*operator, "==" | "!=");
            if let Some(r_side) = r_side {
                let ry_side = if r_side == left { *right } else { *left };
                let conversion = if native(*left).is_none() && native(*right).is_none() {
                    None
                } else {
                    r_conversion(db, *r_side, ry_side)
                };
                return match conversion {
                    Some(conversion) => format!(
                        "{head}. A ry value meets an R value only through a conversion: convert the R side with `{conversion}`"
                    ),
                    None if equality => format!(
                        "{head}. A ry value never equals an R value: convert the R value into ry's types first"
                    ),
                    None => format!(
                        "{head}. A ry value meets an R value only through a conversion such as `Num.from_r()`"
                    ),
                };
            }
            match (native(*left), native(*right)) {
                (Some(left), Some(right)) if left != right && left.is_number() && right.is_number() => {
                    format!(
                        "{head}. Number types are never converted into each other: convert one side, as in `Num.to_{}(x)`",
                        left.name().to_lowercase()
                    )
                }
                _ if equality => format!("{head}, because a value of one type never equals a value of the other"),
                _ => head,
            }
        }
        TypeErrorKind::IntegerDivision { ty } => format!(
            "`/` is not defined on `{}`, because an integer type has no exact quotient. Use `%/%` for floored division, or convert to `F64` with `Num.to_f64()`",
            renderer.render(db, *ty)
        ),
        TypeErrorKind::LiteralOutOfRange { expected } => format!(
            "this literal does not fit `{}`, which cannot hold its value exactly",
            renderer.render(db, *expected)
        ),
        TypeErrorKind::ArrayMissingValue => "a `List` holds no missing values. Mark an item that may be missing with a tag instead, as in `[:Some(1), :None]`".to_owned(),
        TypeErrorKind::ConflictingTags { first, second } => format!(
            "these branches build `{}` and `{}`, one tag with two payload shapes. Within a union a tag has one shape, so that a `match` can tell its cases apart",
            renderer.render(db, *first),
            renderer.render(db, *second)
        ),
    }
}

fn match_finding_diagnostic(text: &str, finding: &MatchFinding, offset: TextSize) -> Diagnostic {
    let range = finding.range + offset;
    match &finding.kind {
        MatchFindingKind::Unreachable { arm } => {
            let diagnostic = Diagnostic::new(
                range,
                Severity::Warning,
                "unreachable-pattern",
                "this arm is unreachable: the arms above it already match every value its pattern matches".to_owned(),
            );
            // An arm that never runs can go without changing what the program does.
            match whole_lines(text, *arm + offset) {
                Some(lines) => diagnostic.with_fix(
                    Applicability::Safe,
                    "Remove the unreachable arm".to_owned(),
                    lines,
                    String::new(),
                ),
                None => diagnostic,
            }
        }
        MatchFindingKind::NonExhaustive {
            missing,
            more,
            expression,
        } => {
            let message = if missing.iter().all(|case| case == "_") {
                "this `match` does not handle every value: add a catch-all `_ => ...` arm"
                    .to_owned()
            } else {
                let mut cases: Vec<String> =
                    missing.iter().map(|case| format!("`{case}`")).collect();
                if *more {
                    cases.push("more".to_owned());
                }
                let listed = and_list(&cases);
                let (arm, pronoun) = if cases.len() == 1 {
                    ("an arm", "it")
                } else {
                    ("arms", "them")
                };
                format!(
                    "this `match` does not handle {listed}: add {arm} for {pronoun}, or a catch-all `_ => ...` arm"
                )
            };
            let diagnostic =
                Diagnostic::new(range, Severity::Error, "non-exhaustive-match", message);
            match missing_arms_fix(text, missing, *expression + offset) {
                Some((title, at, arms)) => {
                    diagnostic.with_fix(Applicability::Unsafe, title, at, arms)
                }
                None => diagnostic,
            }
        }
    }
}

/// `range` widened to the whole lines it covers, newline included, when nothing else shares
/// those lines; otherwise `None`, because removing part of a line could join two statements.
fn whole_lines(text: &str, range: TextRange) -> Option<TextRange> {
    let start = usize::from(range.start());
    let end = usize::from(range.end());
    let before = text.get(..start)?;
    let line_start = before.rfind('\n').map_or(0, |newline| newline + 1);
    if !before[line_start..].trim().is_empty() {
        return None;
    }
    let after = text.get(end..)?;
    let line_end = after
        .find('\n')
        .map_or(text.len(), |newline| end + newline + 1);
    if !text.get(end..line_end)?.trim().is_empty() {
        return None;
    }
    Some(TextRange::new(
        TextSize::try_from(line_start).ok()?,
        TextSize::try_from(line_end).ok()?,
    ))
}

/// One arm per missing case, each stopping with an error, inserted on their own lines before
/// the `match`'s closing brace, indented like the first arm and ended like the file's lines. A
/// `match` written on one line gets no fix, since there is no line to put the arms on. Unsafe:
/// the arms silence the finding without handling anything.
fn missing_arms_fix(
    text: &str,
    missing: &[String],
    expression: TextRange,
) -> Option<(String, TextRange, String)> {
    let end = usize::from(expression.end());
    let brace = end.checked_sub(1)?;
    if text.get(brace..end)? != "}" {
        return None;
    }
    let before = text.get(..brace)?;
    let line_start = before.rfind('\n')? + 1;
    if !before[line_start..].trim().is_empty() || line_start <= usize::from(expression.start()) {
        return None;
    }
    // The first line after the `match` line is the first arm (or a comment beside it), which
    // sets the arms' indent even when a later arm continues over several lines. With no arm yet,
    // the arms go one level inside the closing brace.
    let first_line_end = usize::from(expression.start())
        + text.get(usize::from(expression.start())..)?.find('\n')?
        + 1;
    let indent = before
        .get(first_line_end..line_start)
        .unwrap_or_default()
        .lines()
        .find(|line| !line.trim().is_empty())
        .map(|line| line[..line.len() - line.trim_start().len()].to_owned())
        .unwrap_or_else(|| {
            let brace_line = &before[line_start..];
            format!("{brace_line}  ")
        });
    let newline = if before[..line_start].ends_with("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let arms: String = missing
        .iter()
        .map(|case| format!("{indent}{case} => stop(\"not handled yet\"){newline}"))
        .collect();
    let title = if missing.len() == 1 {
        format!("Add an arm for `{}`", missing[0])
    } else {
        "Add arms for the missing cases".to_owned()
    };
    let at = TextSize::try_from(line_start).ok()?;
    Some((title, TextRange::empty(at), arms))
}

/// Names variables `T`/`U`/`V` in first-occurrence order. Share one renderer
/// across every type in a message: a fresh one restarts the numbering.
#[derive(Default)]
pub struct TypeRenderer<'db> {
    names: Vec<(RenderedVar<'db>, String)>,
}

#[derive(PartialEq, Eq)]
enum RenderedVar<'db> {
    Inference(InferenceVar),
    Rigid(Name<'db>),
}

impl<'db> TypeRenderer<'db> {
    /// `[]` binds tighter than `|` and `->`, so a union or function element is parenthesized.
    fn render_postfix_operand(&mut self, db: &'db dyn Db, element: Ty<'db>) -> String {
        let rendered = self.render(db, element);
        match element.kind(db) {
            TyKind::Union(_) | TyKind::Function(_) => format!("({rendered})"),
            _ => rendered,
        }
    }

    pub fn render(&mut self, db: &'db dyn Db, ty: Ty<'db>) -> String {
        match ty.kind(db) {
            TyKind::Any => "Any".to_owned(),
            TyKind::Unknown => "Unknown".to_owned(),
            TyKind::Null => "NULL".to_owned(),
            TyKind::Scalar(atomic) => atomic_name(*atomic).to_owned(),
            TyKind::Native(native) => native.name().to_owned(),
            TyKind::Family(result, operand) => {
                format!("{}<{}>", result.head(), self.render(db, *operand))
            }
            TyKind::Compared(left, right) => format!(
                "{}<{}, {}>",
                FamilyResult::Comparison.head(),
                self.render(db, *left),
                self.render(db, *right)
            ),
            TyKind::Vector(element) => format!("{}[]", self.render_postfix_operand(db, *element)),
            TyKind::NamedVector(element) => {
                format!("{}[named]", self.render_postfix_operand(db, *element))
            }
            TyKind::List(element) => format!("list[{}]", self.render(db, *element)),
            TyKind::NamedList(element) => format!("list[named: {}]", self.render(db, *element)),
            TyKind::Tuple(items) => format!("list{{{}}}", self.render_items(db, items)),
            TyKind::Record(fields) => format!("list{{{}}}", self.render_fields(db, fields)),
            TyKind::OpenRecord([]) => "list{..}".to_owned(),
            TyKind::Environment(fields) => {
                format!("environment{{{}}}", self.render_fields(db, fields))
            }
            TyKind::OpenRecord(fields) => {
                format!("list{{{}, ..}}", self.render_fields(db, fields))
            }
            TyKind::NativeTuple(items) => format!("Tuple{{{}}}", self.render_items(db, items)),
            TyKind::NativeRecord(fields, row) => {
                let fields = self.render_native_fields(db, fields);
                let fields = self.with_row(db, fields, *row);
                format!("Record{{{fields}}}")
            }
            TyKind::Tag(name, payload) => {
                let name = name.text(db);
                match payload.map(|payload| payload.kind(db)) {
                    None => format!(":{name}"),
                    Some(TyKind::NativeTuple(items)) => {
                        format!(":{name}({})", self.render_items(db, items))
                    }
                    Some(TyKind::NativeRecord(fields, _)) => {
                        format!(":{name}({})", self.render_native_fields(db, fields))
                    }
                    Some(_) => format!(":{name}(Unknown)"),
                }
            }
            TyKind::OtherTags => "..".to_owned(),
            TyKind::Frame(kind @ FrameKind::GroupBy { keys, .. }, Some(columns), row)
                if *keys > 0 =>
            {
                let (keys, rest) = columns.split_at((*keys as usize).min(columns.len()));
                let keys = self.render_fields(db, keys);
                let rest = self.render_fields(db, rest);
                let rest = self.with_row(db, rest, *row);
                format!("{}{{{keys}; {rest}}}", kind.head())
            }
            TyKind::Frame(kind, Some(columns), row) => {
                let columns = self.render_fields(db, columns);
                let columns = self.with_row(db, columns, *row);
                format!("{}{{{columns}}}", kind.head())
            }
            TyKind::Frame(kind, None, _) => kind.head().to_owned(),
            TyKind::Function(function) => self.render_function(db, function),
            TyKind::Union(members) => {
                let members: Vec<String> = members
                    .iter()
                    .map(|&member| {
                        // `->` extends over a whole union, so a function member needs its
                        // parentheses or the rendered type means something else.
                        let rendered = self.render(db, member);
                        match member.kind(db) {
                            TyKind::Function(_) => format!("({rendered})"),
                            _ => rendered,
                        }
                    })
                    .collect();
                members.join(" | ")
            }
            TyKind::Named(name, arguments) => {
                if arguments.is_empty() {
                    name.text(db).to_owned()
                } else {
                    let arguments: Vec<String> = arguments
                        .iter()
                        .map(|&argument| self.render(db, argument))
                        .collect();
                    format!("{}<{}>", name.text(db), arguments.join(", "))
                }
            }
            TyKind::Var(var) => self.variable_name(db, RenderedVar::Inference(*var)),
            TyKind::Rigid(name) => self.variable_name(db, RenderedVar::Rigid(*name)),
        }
    }

    pub fn render_scheme(&mut self, db: &'db dyn Db, scheme: &TypeScheme<'db>) -> String {
        match self.render_binder_prefix(db, &scheme.binders) {
            Some(prefix) => format!("{prefix} {}", self.render(db, scheme.body)),
            None => self.render(db, scheme.body),
        }
    }

    /// Registers each binder's display name so the body rendered afterwards through
    /// this renderer reuses them.
    pub fn render_binder_prefix(
        &mut self,
        db: &'db dyn Db,
        binders: &[Binder<'db>],
    ) -> Option<String> {
        if binders.is_empty() {
            return None;
        }
        let binders: Vec<String> = binders
            .iter()
            .map(|binder| {
                let rendered = self.variable_name(db, RenderedVar::Rigid(binder.name));
                match binder.bound {
                    Bound::Type(bound) => format!("{rendered}: {}", self.render(db, bound)),
                    Bound::Constraint(constraint) => match constraint.spelling() {
                        Some(spelling) => format!("{rendered}: {spelling}"),
                        None => rendered,
                    },
                }
            })
            .collect();
        Some(format!("<{}>", binders.join(", ")))
    }

    fn render_items(&mut self, db: &'db dyn Db, items: &[Ty<'db>]) -> String {
        let items: Vec<String> = items.iter().map(|&item| self.render(db, item)).collect();
        items.join(", ")
    }

    /// `fields` followed by `..R` when a row stands for more of them.
    fn with_row(&mut self, db: &'db dyn Db, fields: String, row: Option<Ty<'db>>) -> String {
        let Some(row) = row else {
            return fields;
        };
        let row = self.render(db, row);
        if fields.is_empty() {
            format!("..{row}")
        } else {
            format!("{fields}, ..{row}")
        }
    }

    fn render_native_fields(&mut self, db: &'db dyn Db, fields: &[NativeField<'db>]) -> String {
        let fields: Vec<String> = fields
            .iter()
            .map(|field| {
                let name = field.name.text(db);
                if is_syntactic_name(name) {
                    format!("{name}: {}", self.render(db, field.ty))
                } else {
                    format!("`{name}`: {}", self.render(db, field.ty))
                }
            })
            .collect();
        fields.join(", ")
    }

    fn render_fields(&mut self, db: &'db dyn Db, fields: &[RecordField<'db>]) -> String {
        let fields: Vec<String> = fields
            .iter()
            .map(|field| {
                let name = field.name.text(db);
                // Rendered types must be copyable into annotations, and an unquoted
                // non-syntactic name can even parse as a different type
                // (`list{a,b: integer}`).
                if is_syntactic_name(name) {
                    format!("{name}: {}", self.render(db, field.ty))
                } else {
                    format!("`{name}`: {}", self.render(db, field.ty))
                }
            })
            .collect();
        fields.join(", ")
    }

    fn render_function(&mut self, db: &'db dyn Db, function: &FunctionType<'db>) -> String {
        let mut parameters = Vec::new();
        for ty in function.positional.iter() {
            parameters.push(self.render(db, *ty));
        }
        for (index, field) in function.named.iter().enumerate() {
            // The rest parameter sits at its declared position: R matches remaining
            // positional arguments into it.
            if let Some(rest) = &function.variadic
                && rest.preceding_named == index
            {
                parameters.push(format!("...: {}", self.render(db, rest.element)));
            }
            let name = if field.optional {
                format!("[{}]", field.name.text(db))
            } else {
                field.name.text(db).to_owned()
            };
            parameters.push(format!("{name}: {}", self.render(db, field.ty)));
        }
        if let Some(rest) = &function.variadic
            && rest.preceding_named >= function.named.len()
        {
            parameters.push(format!("...: {}", self.render(db, rest.element)));
        }
        let ret = self.render(db, function.ret);
        format!("fn({}) -> {}", parameters.join(", "), ret)
    }

    /// A declared type parameter keeps the name its signature gives it, so `<N: numeric>` reads
    /// as `N` in a message; other variables take the next free letter.
    fn variable_name(&mut self, db: &'db dyn Db, var: RenderedVar<'db>) -> String {
        if let Some((_, name)) = self.names.iter().find(|(existing, _)| *existing == var) {
            return name.clone();
        }
        let declared = match var {
            RenderedVar::Rigid(name) => Some(name.text(db))
                .filter(|text| text.starts_with(|first: char| first.is_ascii_alphabetic())),
            RenderedVar::Inference(_) => None,
        };
        let taken = |names: &[(RenderedVar<'db>, String)], candidate: &str| {
            names.iter().any(|(_, name)| name == candidate)
        };
        let name = match declared {
            Some(text) if !taken(&self.names, text) => text.to_owned(),
            Some(text) => (1..)
                .map(|suffix| format!("{text}{suffix}"))
                .find(|candidate| !taken(&self.names, candidate))
                .unwrap_or_default(),
            None => (0..)
                .map(|index| {
                    let letter = (b'T' + (index % 7) as u8) as char;
                    match index / 7 {
                        0 => letter.to_string(),
                        suffix => format!("{letter}{suffix}"),
                    }
                })
                .find(|candidate| !taken(&self.names, candidate))
                .unwrap_or_default(),
        };
        self.names.push((var, name.clone()));
        name
    }
}

fn operand_description(expected: OperandExpectation) -> &'static str {
    match expected {
        OperandExpectation::Numeric => "a numeric value (`integer` or `double`)",
        OperandExpectation::ScalarNumeric => "a scalar numeric value (`integer` or `double`)",
        OperandExpectation::Logical => "a `logical` value",
        OperandExpectation::Comparable => "a comparable value (numeric, `character`, or `logical`)",
    }
}

fn quoted_list<'a>(items: impl IntoIterator<Item = &'a str>) -> String {
    items
        .into_iter()
        .map(|item| format!("`{item}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn and_list(items: &[String]) -> String {
    match items.split_last() {
        Some((last, [])) => last.clone(),
        Some((last, rest)) => format!("{} and {last}", rest.join(", ")),
        None => String::new(),
    }
}

fn format_constraint_violation<'db>(
    db: &'db dyn Db,
    renderer: &mut TypeRenderer<'db>,
    constraint: Constraint,
    found: Ty<'db>,
) -> String {
    let rendered = renderer.render(db, found);
    let description = constraint_description(constraint);
    match (constraint, found.kind(db)) {
        // `Date` has arithmetic with a number, so the message says what it lacks.
        (Constraint::Numeric | Constraint::Num, TyKind::Named(..)) => format!(
            "expected {description} or a class with arithmetic between two of its values, found `{rendered}`"
        ),
        // A class may satisfy `arithmetic` by declaring an operator method, so a class that
        // fails it is told what it lacks; a plain value is not, because that would be noise.
        (Constraint::Arithmetic, TyKind::Named(..)) => {
            format!("expected {description} or a class with arithmetic, found `{rendered}`")
        }
        // A ry number meets a value that takes R's numbers only (`x / 2`, `x + 1`, a
        // condition, a declared `numeric`), so the fix is to compute in ry numbers.
        (Constraint::Numeric | Constraint::Arithmetic, TyKind::Native(native))
            if native.is_number() =>
        {
            format!(
                "expected {description}, found `{rendered}`: this takes R's numbers only. To compute in ry numbers, declare the parameter `{rendered}`"
            )
        }
        (Constraint::Num, TyKind::Rigid(_)) => format!(
            "expected {description}, found `{rendered}`. Declare `<{rendered}: num>` to combine two of its values, because `arithmetic` admits classes such as `Date` that only add a number"
        ),
        (Constraint::Numeric, TyKind::Rigid(_)) => format!(
            "expected {description}, found `{rendered}`. This arithmetic gives an R number, so declare `<{rendered}: numeric>`, which admits R's numbers and the classes with arithmetic between two of their values"
        ),
        (Constraint::Arithmetic, TyKind::Rigid(_)) => format!(
            "expected {description}, found `{rendered}`. This arithmetic takes R's numbers and the classes with arithmetic, so declare `<{rendered}: arithmetic>`"
        ),
        (
            Constraint::ArithmeticOrNumber
            | Constraint::ArithmeticOrF64
            | Constraint::NumericOrF64
            | Constraint::ComparableOrNumber
            | Constraint::ComparableOrOrdered
            | Constraint::ComparableOrStr
            | Constraint::EquatableOrNumber
            | Constraint::EquatableOrStr
            | Constraint::Eq,
            TyKind::Rigid(_),
        ) => {
            let spelling = constraint.spelling().unwrap_or("num");
            format!(
                "expected {description}, found `{rendered}`. Declare `<{rendered}: {spelling}>`"
            )
        }
        _ => format!("expected {description}, found `{rendered}`"),
    }
}

fn constraint_description(constraint: Constraint) -> &'static str {
    match constraint {
        Constraint::Unconstrained => "a value",
        Constraint::Numeric => "a numeric value (`integer` or `double`)",
        Constraint::Num => "a number (`integer`, `double`, `I64` or `F64`)",
        Constraint::Arithmetic => "a numeric value (`integer` or `double`)",
        Constraint::ArithmeticOrNumber => {
            "a number (`integer`, `double`, `I64` or `F64`) or a class with arithmetic"
        }
        Constraint::ArithmeticOrF64 => {
            "a numeric value (`integer` or `double`), a class with arithmetic, or an `F64`"
        }
        Constraint::NumericOrF64 => "a numeric value (`integer` or `double`) or an `F64`",
        Constraint::AtomicElement => {
            "an atomic value (`logical`, `integer`, `double`, `complex`, `character`, or `raw`)"
        }
        Constraint::Key => "a key (a `logical`, `integer`, `double` or `character` scalar)",
        Constraint::ScalarNumeric => "a scalar numeric value (`integer` or `double`)",
        Constraint::ArrayItem => {
            "a `List` item (a ry value such as a number, `Bool`, `Str`, record, tuple or tag)"
        }
        Constraint::Number => "a ry number (`I64` or `F64`)",
        Constraint::Int => "an `I64`",
        Constraint::Frac => "an `F64`",
        Constraint::Str => "a `Str`",
        Constraint::Eq => "a value `==` can compare (anything but a function or an environment)",
        Constraint::Comparable => {
            "a comparable R value (a numeric, `character` or `logical` value, or a class)"
        }
        Constraint::Equatable => "an R value `==` can compare (an atomic value or a class)",
        Constraint::Ordered => "an ordered ry value (`I64`, `F64` or `Str`)",
        Constraint::ComparableOrNumber => {
            "a value a number compares with (numeric, `character`, `logical`, a class, `I64` or `F64`)"
        }
        Constraint::ComparableOrOrdered => {
            "a value with an order (numeric, `character`, `logical`, a class, `I64`, `F64` or `Str`)"
        }
        Constraint::ComparableOrStr => {
            "a value a string compares with (numeric, `character`, `logical`, a class, or `Str`)"
        }
        Constraint::EquatableOrNumber => {
            "a value `==` can test against a number (an atomic value, a class, `I64` or `F64`)"
        }
        Constraint::EquatableOrStr => {
            "a value `==` can test against a string (an atomic value, a class, or `Str`)"
        }
        Constraint::WholeLiteral { .. } | Constraint::FracLiteral => "a number",
        Constraint::StrLiteral => "a string",
        Constraint::BoolLiteral => "`TRUE` or `FALSE`",
    }
}

fn atomic_name(atomic: Atomic) -> &'static str {
    match atomic {
        Atomic::Logical => "logical",
        Atomic::Integer => "integer",
        Atomic::Double => "double",
        Atomic::Complex => "complex",
        Atomic::Character => "character",
        Atomic::Raw => "raw",
    }
}

/// The conversion that turns the R value `r_side` into the ry type `ry_side`, when one does.
fn r_conversion(db: &dyn Db, r_side: Ty<'_>, ry_side: Ty<'_>) -> Option<&'static str> {
    let native = match ry_side.kind(db) {
        TyKind::Native(native) => Some(*native),
        _ => None,
    };
    match r_side.kind(db) {
        TyKind::Scalar(Atomic::Character) if native == Some(NativeScalar::Str) => {
            Some("Str.from_r()")
        }
        TyKind::Scalar(Atomic::Logical) if native == Some(NativeScalar::Bool) => {
            Some("Bool.from_r()")
        }
        TyKind::Scalar(Atomic::Integer | Atomic::Double)
            if native.is_some_and(NativeScalar::is_number) =>
        {
            Some("Num.from_r()")
        }
        TyKind::Vector(_) if array_element(db, ry_side).is_some() => Some("List.from_r()"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use {super::*, crate::RootDatabase};

    #[test]
    fn renderer_shares_names_across_both_sides() {
        let db = RootDatabase::default();
        let mut renderer = TypeRenderer::default();
        let t = Ty::new(&db, TyKind::Rigid(Name::new(&db, "A")));
        let u = Ty::new(&db, TyKind::Rigid(Name::new(&db, "B")));
        assert_eq!(renderer.render(&db, t), "A");
        assert_eq!(renderer.render(&db, u), "B");
        assert_eq!(renderer.render(&db, t), "A");
    }
}
