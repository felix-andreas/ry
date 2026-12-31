//! Precedence follows R's `gram.y`. Newlines are trivia inside `(`/`[`/`[[`
//! groups and end a complete statement at top level and directly inside `{}`;
//! `else` may follow a newline only when a group or brace encloses the `if`.

use {
    crate::{
        Classed, Lookahead, Parse, SyntaxError, Unexpected,
        annotation::is_definition_keyword,
        kind::SyntaxKind::{self, *},
        lexer::{Token, lex, raw_string_content},
        tree::{Checkpoint, TreeBuilder},
        validation::validate,
    },
    std::{cell::Cell, sync::Arc},
    text_size::{TextRange, TextSize},
};

pub fn parse(text: &str) -> Parse {
    let (tokens, lexer_errors) = lex(text);
    let mut offsets = Vec::with_capacity(tokens.len() + 1);
    let mut offset = 0usize;
    for token in &tokens {
        offsets.push(offset);
        offset += usize::from(token.len);
    }
    offsets.push(offset);

    // A tree holds about 1.6 elements per token (the tokens plus their nodes).
    let builder = TreeBuilder::with_capacity(tokens.len() + tokens.len() * 3 / 4);
    let mut parser = Parser {
        text,
        tokens,
        offsets,
        pos: 0,
        builder,
        errors: lexer_errors,
        groups: vec![0],
        depth: 0,
        in_annotation: false,
        type_region: false,
        inline_type: false,
        type_brackets: 0,
        deferred_trivia: None,
        annotation_reported: false,
        annotation_unclosed_reported: false,
        statement_had_lexer_error: false,
        statement_left_group_open: false,
        spread_allowed: false,
        equals_assigns: true,
        examined: Cell::new(0),
        statement_start: None,
        lambda_on_one_line: None,
        format_string_end: 0,
        lookahead: Vec::new(),
    };
    parser.source_file();
    let tree = parser.builder.finish(text);
    validate(&tree, &mut parser.errors);
    Parse::new(Arc::new(tree), parser.errors, parser.lookahead)
}

/// Deeper nesting reports an error instead of overflowing the stack.
const MAX_DEPTH: u32 = 500;

struct Parser<'a> {
    text: &'a str,
    tokens: Vec<Token>,
    /// One extra trailing entry: the total length.
    offsets: Vec<usize>,
    pos: usize,
    builder: TreeBuilder,
    errors: Vec<SyntaxError>,
    /// `{` pushes 0, `(`/`[`/`[[` increment the top, closers undo; newlines are
    /// significant iff the top is 0.
    groups: Vec<u32>,
    depth: u32,
    in_annotation: bool,
    /// Set while parsing type grammar, in a `#:` region or inline. The type grammar
    /// cannot resynchronize, so only a region's first error is reported; the rest
    /// are consequences.
    type_region: bool,
    /// Inline type grammar sits in R code, so its trivia follows R's newline rules
    /// instead of a `#:` region's.
    inline_type: bool,
    /// Brackets open in the current inline type. R does not track them, so the type
    /// grammar does: inside one, a line break continues the type.
    type_brackets: u32,
    /// Where trivia skipped by inline type grammar starts. It is emitted only when the
    /// type continues past it, so trivia after the type stays outside its node.
    deferred_trivia: Option<usize>,
    annotation_reported: bool,
    /// Unclosed openers are found only at the end of their construct, after the
    /// inner consequences, so one such report gets through regardless.
    annotation_unclosed_reported: bool,
    /// The lexer's diagnostic is already precise, so the statement boundary
    /// does not report again.
    statement_had_lexer_error: bool,
    /// The unclosed-opener error is the whole story and the ending newline was
    /// eaten as trivia, so the boundary check neither reports nor recovers.
    statement_left_group_open: bool,
    /// Set by a parenthesized record or tuple literal for its own item list, the one place a
    /// leading `..base` is a record update's spread. The list clears it before parsing any item,
    /// so it never reaches a nested list.
    spread_allowed: bool,
    /// Whether `=` assigns where the parser stands. R's grammar has it only where a statement
    /// can be: at the top level, in `{` and `(`, as a body, and after a unary `?`.
    equals_assigns: bool,
    /// The furthest token index the current top-level statement has read or stood on. Every
    /// read of a token at or past `pos` goes through [`Parser::kind_at`], [`Parser::token_str`]
    /// or [`Parser::adjacent`], which keep it.
    examined: Cell<usize>,
    /// Where the top-level statement being parsed starts.
    statement_start: Option<usize>,
    /// The token of a lambda's `\` whose `(` must follow on the same line.
    lambda_on_one_line: Option<usize>,
    /// The token that closes the outermost f-string last opened, or the token count when
    /// nothing closes it.
    format_string_end: usize,
    lookahead: Vec<Lookahead>,
}

impl Parser<'_> {
    fn current(&self) -> Option<SyntaxKind> {
        self.kind_at(self.pos)
    }

    fn kind_at(&self, pos: usize) -> Option<SyntaxKind> {
        self.examine(pos);
        self.tokens.get(pos).map(|token| token.kind)
    }

    fn examine(&self, pos: usize) {
        self.examined.set(self.examined.get().max(pos));
    }

    fn at(&self, kind: SyntaxKind) -> bool {
        self.current() == Some(kind)
    }

    fn token_str(&self, pos: usize) -> &str {
        self.examine(pos);
        &self.text[self.offsets[pos]..self.offsets[pos + 1]]
    }

    fn token_range(&self, pos: usize) -> TextRange {
        let (start, end) = if pos < self.tokens.len() {
            (self.offsets[pos], self.offsets[pos + 1])
        } else {
            (self.text.len(), self.text.len())
        };
        TextRange::new(TextSize::from(start as u32), TextSize::from(end as u32))
    }

    fn peek_significant(
        &self,
        mut pos: usize,
        across_newlines: bool,
    ) -> Option<(SyntaxKind, usize)> {
        loop {
            match self.kind_at(pos)? {
                WHITESPACE | COMMENT => pos += 1,
                NEWLINE if across_newlines => pos += 1,
                ANNOTATION_MARKER => pos = self.annotation_region_end(pos),
                kind => return Some((kind, pos)),
            }
        }
    }

    fn annotation_region_end(&self, mut pos: usize) -> usize {
        let kind_at = |pos: usize| self.kind_at(pos);
        loop {
            while kind_at(pos).is_some_and(|kind| kind != NEWLINE) {
                pos += 1;
            }
            if kind_at(pos).is_none() {
                return pos;
            }
            let mut lookahead = pos + 1;
            while kind_at(lookahead) == Some(WHITESPACE) {
                lookahead += 1;
            }
            if kind_at(lookahead) != Some(ANNOTATION_MARKER) {
                return pos;
            }
            pos = lookahead + 1;
        }
    }

    fn newlines_significant(&self) -> bool {
        *self.groups.last().expect("group stack is never empty") == 0
    }

    fn else_allowed_across_newline(&self) -> bool {
        !self.newlines_significant() || self.groups.len() > 1
    }

    fn bump(&mut self) {
        self.flush_deferred_trivia();
        let kind = self.current().expect("bump at end of input");
        if self.inline_type {
            match kind {
                L_PAREN | L_BRACKET | L_BRACKET2 | L_BRACE | LESS => self.type_brackets += 1,
                R_PAREN | R_BRACKET | R_BRACE | GREATER => {
                    self.type_brackets = self.type_brackets.saturating_sub(1)
                }
                _ => {}
            }
        }
        // The lexer reads an f-string as one unit, lines inside its `{}` included, so whatever
        // opens one has read up to the quote that closes it.
        if kind == FSTRING_START && self.pos >= self.format_string_end {
            let mut open = 0usize;
            self.format_string_end = self.tokens.len();
            for (index, token) in self.tokens.iter().enumerate().skip(self.pos) {
                match token.kind {
                    FSTRING_START => open += 1,
                    FSTRING_END => open -= 1,
                    _ => {}
                }
                if open == 0 {
                    self.format_string_end = index;
                    break;
                }
            }
            self.examine(self.format_string_end);
        }
        self.builder.token(kind, self.tokens[self.pos].len);
        self.pos += 1;
        self.examine(self.pos);
    }

    fn start(&mut self, kind: SyntaxKind) {
        self.flush_deferred_trivia();
        self.builder.start_node(kind);
    }

    fn flush_deferred_trivia(&mut self) {
        if let Some(start) = self.deferred_trivia.take() {
            for pos in start..self.pos {
                let token = self.tokens[pos];
                self.builder.token(token.kind, token.len);
            }
        }
    }

    fn start_at(&mut self, checkpoint: Checkpoint, kind: SyntaxKind) {
        self.builder.start_node_at(checkpoint, kind);
    }

    fn finish(&mut self) {
        self.builder.finish_node();
    }

    fn checkpoint(&mut self) -> Checkpoint {
        self.flush_deferred_trivia();
        self.builder.checkpoint()
    }

    /// Wraps the current token alone in a `kind` node.
    fn wrap(&mut self, kind: SyntaxKind) {
        self.start(kind);
        self.bump();
        self.finish();
    }

    /// Annotation parsing must not run past the `#:` region ending at `end`.
    fn ann_at(&self, kind: SyntaxKind, end: usize) -> bool {
        self.pos < end && self.at(kind)
    }

    fn error_here(&mut self, message: impl Into<String>) {
        let range = self.token_range(self.pos);
        self.error_at(range, message);
    }

    fn error_at(&mut self, range: TextRange, message: impl Into<String>) {
        if self.type_region {
            if self.annotation_reported {
                return;
            }
            self.annotation_reported = true;
        }
        self.push_error(range, message);
    }

    fn error_unclosed(&mut self, range: TextRange, message: impl Into<String>) {
        let reported = self.errors.len();
        if !self.type_region {
            self.error_at(range, message);
        } else if !self.annotation_unclosed_reported {
            self.annotation_unclosed_reported = true;
            self.annotation_reported = true;
            self.push_error(range, message);
        }
        if let Some(error) = self.errors.get_mut(reported) {
            error.incomplete = true;
        }
    }

    fn error_expected(&mut self, what: &str) {
        let found = self.describe_current();
        self.error_here(format!("expected {what}, found {found}"));
    }

    fn push_error(&mut self, range: TextRange, message: impl Into<String>) {
        // After a final line break, the input's end sits on a line the file does not show, so
        // an error there moves to just past the last code, where a missing token would go.
        let start = usize::from(range.start()).min(self.text.len());
        let code_end = self.text[..start].trim_end().len();
        let range = match code_end > 0
            && start == self.text.len()
            && self.text[code_end..].contains('\n')
        {
            true => TextRange::empty(TextSize::from(code_end as u32)),
            false => range,
        };
        let mut error = SyntaxError::new(message, self.on_one_line(range));
        error.in_annotation = self.in_annotation;
        match self.peek_significant(self.pos, true) {
            Some((_, pos)) => error.unexpected = Unexpected::Token(self.token_range(pos)),
            None => error.incomplete = true,
        }
        self.errors.push(error);
    }

    /// Reports a construct that parsed in full but breaks one of ry's own rules, such as a
    /// record that mixes named and unnamed items. Neither the token after it nor the end of the
    /// input has anything to do with the error, so a console must not wait for more input.
    fn error_rule(&mut self, range: TextRange, message: impl Into<String>) {
        let reported = self.errors.len();
        self.error_at(range, message);
        if let Some(error) = self.errors.get_mut(reported) {
            error.incomplete = false;
            error.unexpected = Unexpected::Nothing;
        }
    }

    /// Reports an error on the line break the parser stands on, where GNU R's parser stops
    /// too: the break itself is the unexpected token, not what the next line starts with. The
    /// end of the input ends its last line.
    fn error_at_line_break(&mut self, message: impl Into<String>) {
        let reported = self.errors.len();
        let (range, unexpected) = match self.current() {
            Some(_) => {
                let line_break = self.token_range(self.pos);
                (line_break, Unexpected::Token(line_break))
            }
            None => (
                self.last_character_before(self.text.len()),
                Unexpected::EndOfLine,
            ),
        };
        self.error_at(range, message);
        if let Some(error) = self.errors.get_mut(reported) {
            error.incomplete = false;
            error.unexpected = unexpected;
        }
    }

    /// A range crossing a line break (an error at a newline token) collapses onto
    /// the last code character of its first line.
    fn on_one_line(&self, range: TextRange) -> TextRange {
        let text = &self.text[..usize::from(range.end()).min(self.text.len())];
        let Some(break_offset) = text[usize::from(range.start())..]
            .find('\n')
            .map(|index| usize::from(range.start()) + index)
        else {
            return range;
        };
        self.last_character_before(break_offset)
    }

    fn last_character_before(&self, offset: usize) -> TextRange {
        let end = self.text[..offset].trim_end().len();
        let start = self.text[..end]
            .char_indices()
            .next_back()
            .map_or(end, |(index, _)| index);
        TextRange::new(TextSize::from(start as u32), TextSize::from(end as u32))
    }

    /// Anchored after the previous element so the report stays on its line.
    fn separator_gap(&self) -> TextRange {
        let end = (0..self.pos)
            .rev()
            .find(|&index| !matches!(self.tokens[index].kind, WHITESPACE | COMMENT | NEWLINE))
            .map(|index| self.token_range(index).end())
            .unwrap_or_else(|| self.token_range(self.pos).start());
        TextRange::empty(end)
    }

    fn describe_current(&self) -> &'static str {
        match self.current() {
            None => "end of file",
            Some(NEWLINE) => "end of line",
            Some(kind) => kind.display(),
        }
    }

    /// Tells an unclosed opener from a forgotten separator: an assigning line is
    /// the next statement. `=` is excluded because `name = value` in a list is a
    /// named argument missing its comma, which is also R's reading.
    fn starts_new_statement(&self) -> bool {
        match self.current() {
            Some(IF_KW | FOR_KW | WHILE_KW | REPEAT_KW) => true,
            Some(IDENT) if self.type_definition_ahead() => true,
            Some(IDENT | STRING) => {
                matches!(
                    self.peek_significant(self.pos + 1, false)
                        .map(|(kind, _)| kind),
                    Some(LESS_MINUS | LESS2_MINUS)
                ) || self.annotated_binding_ahead().is_some()
            }
            _ => false,
        }
    }

    /// Scans backwards: the newline was already consumed by the preceding element.
    fn crossed_line(&self) -> bool {
        self.tokens[..self.pos]
            .iter()
            .rev()
            .find(|token| !matches!(token.kind, WHITESPACE | COMMENT))
            .is_some_and(|token| token.kind == NEWLINE)
    }

    /// Records the construct that began at token `start` when its parse read past the token
    /// the parser stands on, or read the end of the text.
    fn record_lookahead(&mut self, start: usize) {
        let examined = self.examined.get();
        if examined <= self.pos && examined < self.tokens.len() {
            return;
        }
        let end = match self.offsets.get(examined + 1) {
            Some(&end) => end,
            None => self.text.len() + 1,
        };
        self.lookahead.push(Lookahead {
            statement: TextSize::from(self.offsets[start] as u32),
            end: TextSize::from(end as u32),
        });
    }

    fn eat_trivia(&mut self, across_newlines: bool) {
        loop {
            match self.current() {
                Some(WHITESPACE | COMMENT) => self.bump(),
                Some(NEWLINE) if across_newlines || !self.newlines_significant() => self.bump(),
                Some(ANNOTATION_MARKER) => self.annotation(),
                _ => return,
            }
        }
    }

    fn annotation(&mut self) {
        // Between top-level statements no statement's lookahead covers the annotation, so it
        // records its own.
        let between_statements = self.statement_start.is_none();
        let start = self.pos;
        if between_statements {
            self.examined.set(start);
        }
        self.start(ANNOTATION);
        self.in_annotation = true;
        self.type_region = true;
        self.annotation_reported = false;
        self.annotation_unclosed_reported = false;
        let end = self.annotation_region_end(self.pos);
        loop {
            self.ann_trivia(end);
            if self.pos >= end {
                break;
            }
            let before = self.pos;
            if self.at(AT) {
                self.ann_directive(end);
            } else {
                self.ann_type(end, true);
            }
            if self.pos == before {
                self.bump();
            }
        }
        self.in_annotation = false;
        self.type_region = false;
        self.finish();
        if between_statements {
            self.record_lookahead(start);
        }
    }

    fn ann_trivia(&mut self, end: usize) {
        if self.inline_type {
            let start = self.pos;
            loop {
                match self.current() {
                    Some(WHITESPACE) => self.pos += 1,
                    Some(NEWLINE | COMMENT) if !self.inline_newlines_significant() => self.pos += 1,
                    _ => break,
                }
            }
            if self.pos > start && self.deferred_trivia.is_none() {
                self.deferred_trivia = Some(start);
            }
            return;
        }
        while self.pos < end
            && matches!(
                self.current(),
                Some(WHITESPACE | NEWLINE | ANNOTATION_MARKER | COMMENT)
            )
        {
            // `#` after an annotation starts a plain comment, so a second `#:` on the line would
            // be read as prose and its type silently dropped.
            if self.at(COMMENT) && self.token_str(self.pos).starts_with("#:") {
                self.error_here(
                    "a second `#:` annotation on this line is read as a comment. Put each annotation on its own `#:` line",
                );
            }
            self.bump();
        }
    }

    /// Inline type grammar continues across a line break where R's grammar would, and
    /// also inside a bracket the type opened.
    fn inline_newlines_significant(&self) -> bool {
        self.newlines_significant() && self.type_brackets == 0
    }

    /// Trivia before a type that must follow, such as after a union's `|` or a
    /// definition's `=`: the type continues on the next line.
    fn ann_trivia_continuing(&mut self, end: usize) {
        self.type_brackets += 1;
        self.ann_trivia(end);
        self.type_brackets -= 1;
    }

    fn adjacent(&self, pos: usize) -> bool {
        self.examine(pos);
        pos > 0
            && pos < self.tokens.len()
            && self.offsets[pos] == self.offsets[pos - 1] + usize::from(self.tokens[pos - 1].len)
    }

    fn ann_directive(&mut self, end: usize) {
        self.start(ANNOTATION_DIRECTIVE);
        debug_assert!(self.at(AT));
        self.bump();
        // `@if-unknown` lexes as `if` `-` `unknown`; adjacent tokens join.
        let name_start = self.pos;
        let mut name = String::new();
        while self.pos < end {
            let joinable = match self.current() {
                Some(IDENT | MINUS) => true,
                Some(kind) => kind.is_keyword(),
                None => false,
            };
            if !joinable || !self.adjacent(self.pos) {
                break;
            }
            name.push_str(self.token_str(self.pos));
            self.bump();
        }
        if name.is_empty() {
            self.error_here("expected a directive name after `@`");
            self.finish();
            return;
        }
        match name.as_str() {
            "type" | "alias" | "opaque" => {
                self.ann_trivia(end);
                if self.ann_at(IDENT, end) {
                    self.wrap(NAME);
                } else {
                    self.error_here(format!("expected a type name after `@{name}`"));
                }
                self.ann_trivia(end);
                if self.ann_at(LESS, end) {
                    self.ann_binder_list(end);
                }
                self.ann_trivia(end);
                self.ann_braced_type(end, &name);
                // Trailing text would otherwise parse as a second annotation and
                // silently refuse the block.
                while self.ann_at(WHITESPACE, end) {
                    self.bump();
                }
                if self.pos < end && !matches!(self.current(), Some(NEWLINE | COMMENT) | None) {
                    self.error_here(format!("unexpected text after the `@{name}` definition"));
                    while self.pos < end && !self.at(NEWLINE) {
                        self.bump();
                    }
                }
            }
            "param" => {
                self.ann_trivia(end);
                match self.current() {
                    Some(IDENT | DOTS) if self.pos < end => {
                        self.wrap(NAME)
                    }
                    Some(L_BRACKET) if self.pos < end => {
                        self.bump();
                        self.ann_trivia(end);
                        if self.ann_at(IDENT, end) {
                            self.wrap(NAME);
                        } else {
                            self.error_here("expected a parameter name inside `[...]`");
                        }
                        self.ann_trivia(end);
                        if self.ann_at(R_BRACKET, end) {
                            self.bump();
                        } else {
                            self.error_here("expected `]` after the optional parameter name");
                        }
                    }
                    // JSDoc writes the type first. This directive writes the
                    // name first, so say which form to use instead of only
                    // reporting the missing name.
                    Some(L_BRACE) if self.pos < end => self.error_here(
                        "expected a parameter name after `@param`. The name comes before the type, as `@param name {TYPE}`",
                    ),
                    _ => self.error_here("expected a parameter name after `@param`"),
                }
                self.ann_trivia(end);
                self.ann_braced_type(end, "param");
            }
            "return" | "returns" => {
                self.ann_trivia(end);
                self.ann_braced_type(end, &name);
            }
            "forall" => loop {
                self.ann_trivia(end);
                if !self.ann_at(IDENT, end) {
                    self.error_here("expected a type parameter name after `@forall`");
                    break;
                }
                self.ann_binder(end);
                self.ann_trivia(end);
                if self.ann_at(COMMA, end) {
                    self.bump();
                } else {
                    break;
                }
            },
            "trust" | "new" | "if-unknown" => {
                self.ann_trivia(end);
                if self.pos < end {
                    self.ann_type(end, false);
                } else {
                    self.error_here(format!("expected a type after `@{name}`"));
                }
            }
            // Purity carries no payload; a type after it is the block's own annotation.
            "pure" => {}
            "strict" => {
                self.ann_trivia(end);
                if self.ann_at(IDENT, end) && self.token_str(self.pos) == "off" {
                    self.bump();
                }
            }
            _ => {
                let range = TextRange::new(
                    self.token_range(name_start).start(),
                    self.token_range(self.pos.saturating_sub(1)).end(),
                );
                self.error_at(range, format!("unknown annotation directive `@{name}`"));
                while self.pos < end {
                    self.bump();
                }
            }
        }
        self.finish();
    }

    fn ann_braced_type(&mut self, end: usize, directive: &str) {
        if self.ann_at(L_BRACE, end) {
            let open_range = self.token_range(self.pos);
            self.bump();
            self.ann_trivia(end);
            if self.at(R_BRACE) || self.pos >= end {
                self.error_here(format!(
                    "expected a type inside `{{...}}` of `@{directive}`"
                ));
            } else {
                // Binders are refused here like any higher-rank position; type
                // parameters belong on `@forall` or `@type Name<T>`.
                self.ann_type(end, false);
            }
            self.ann_trivia(end);
            if self.ann_at(R_BRACE, end) {
                self.bump();
            } else {
                self.error_unclosed(
                    open_range,
                    format!("unclosed `{{` in `@{directive}`; expected a matching `}}`"),
                );
            }
        } else {
            self.error_here(format!("expected `{{TYPE}}` after `@{directive}`"));
        }
    }

    fn ann_type(&mut self, end: usize, allow_binders: bool) {
        if allow_binders && self.ann_at(LESS, end) {
            self.ann_binder_list(end);
            self.ann_trivia(end);
        }
        self.ann_union(end);
    }

    fn ann_binder_list(&mut self, end: usize) {
        self.start(TYPE_BINDER_LIST);
        debug_assert!(self.at(LESS));
        self.bump();
        loop {
            self.ann_trivia(end);
            match self.current() {
                // Only an empty list or a trailing comma reaches `>` here.
                Some(GREATER) if self.pos < end => {
                    self.error_here("expected a type parameter name in `<...>`");
                    self.bump();
                    break;
                }
                Some(IDENT) if self.pos < end => {
                    self.ann_binder(end);
                    self.ann_trivia(end);
                    if self.ann_at(COMMA, end) {
                        self.bump();
                    } else if self.ann_at(GREATER, end) {
                        self.bump();
                        break;
                    } else {
                        self.error_here("expected `,` or `>` in the type parameter list");
                        break;
                    }
                }
                _ => {
                    self.error_here("expected a type parameter name in `<...>`");
                    break;
                }
            }
        }
        self.finish();
    }

    fn ann_binder(&mut self, end: usize) {
        self.start(TYPE_BINDER);
        self.wrap(NAME);
        self.ann_trivia(end);
        if self.ann_at(COLON, end) {
            self.bump();
            self.ann_trivia(end);
            if self.ann_at(IDENT, end) && self.ann_constraint_ahead(end) {
                // A constraint may span words (`scalar numeric`). Trivia is taken
                // only between words: after the last it would pull the next `#:`
                // marker into the binder.
                while self.ann_next_significant(end) == Some(IDENT) {
                    self.wrap(NAME);
                    self.ann_trivia(end);
                }
                self.wrap(NAME);
            } else if self.pos < end && !matches!(self.current(), Some(COMMA | GREATER)) {
                // A union bound: `<U: list[T] | T[]>`.
                self.ann_union(end);
            } else {
                self.error_here("expected a constraint name after `:`");
            }
        }
        self.finish();
    }

    /// Whether the binder bound at the cursor is a constraint's words (`scalar numeric`), which
    /// end at the binder's `,` or `>`, rather than a type such as `list[T] | T[]`.
    fn ann_constraint_ahead(&self, end: usize) -> bool {
        let mut pos = self.pos;
        loop {
            let across_newlines = self.inline_type && self.ann_crosses_lines();
            match self.ann_peek(pos + 1, end, across_newlines) {
                Some((IDENT, at)) => pos = at,
                // A line break ends a `#:` constraint: `@forall T: numeric` is often the last
                // thing on its line, and the next line's tag is no type.
                Some((COMMA | GREATER | NEWLINE, _)) | None => return true,
                Some(_) => return false,
            }
        }
    }

    fn ann_union(&mut self, end: usize) {
        let checkpoint = self.checkpoint();
        // A leading `|` lines the members up when a union spans lines.
        let mut open = self.ann_at(PIPE, end);
        if open {
            self.start(TYPE_UNION);
            self.bump();
            self.ann_trivia_continuing(end);
        }
        self.ann_primary(end);
        loop {
            if self.inline_line_continues_with_pipe() {
                self.ann_trivia_continuing(end);
            } else {
                self.ann_trivia(end);
            }
            if !self.ann_at(PIPE, end) {
                break;
            }
            if !open {
                self.start_at(checkpoint, TYPE_UNION);
                open = true;
            }
            self.bump();
            self.ann_trivia_continuing(end);
            self.ann_primary(end);
        }
        if open {
            self.finish();
        }
    }

    /// An inline union continues on a line that starts with `|`. No R statement can start
    /// with `|`, so reading that line as more of the type takes nothing away from R.
    fn inline_line_continues_with_pipe(&self) -> bool {
        if !self.inline_type || !self.inline_newlines_significant() {
            return false;
        }
        let mut crossed_newline = false;
        let mut pos = self.pos;
        loop {
            match self.kind_at(pos) {
                Some(WHITESPACE | COMMENT) => {}
                Some(NEWLINE) => crossed_newline = true,
                Some(PIPE) => return crossed_newline,
                _ => return false,
            }
            pos += 1;
        }
    }

    fn ann_primary(&mut self, end: usize) {
        if self.pos >= end {
            self.error_here("expected a type");
            return;
        }
        if self.depth >= MAX_DEPTH {
            self.error_here("type nesting is too deep");
            return;
        }
        self.depth += 1;
        self.ann_primary_inner(end);
        self.depth -= 1;
    }

    fn ann_primary_inner(&mut self, end: usize) {
        let checkpoint = self.checkpoint();
        match self.current() {
            Some(LESS) => {
                self.error_here("higher-rank polymorphism is not supported: type parameter binders may only appear at the outermost level");
                // Read the type past the binder so the one finding is not
                // buried under consequences. The `ERROR` wrapper tells lowering
                // the binder's names bind nothing, so they are not reported again.
                self.start(ERROR);
                self.ann_binder_list(end);
                self.finish();
                self.ann_trivia(end);
                self.ann_union(end);
                return;
            }
            Some(L_PAREN) => {
                self.start(TYPE_PAREN);
                let open_range = self.token_range(self.pos);
                self.bump();
                self.ann_trivia(end);
                self.ann_type(end, false);
                self.ann_trivia(end);
                if self.ann_at(R_PAREN, end) {
                    self.bump();
                } else {
                    self.error_unclosed(
                        open_range,
                        "unclosed `(` in this type; expected a matching `)`",
                    );
                }
                self.finish();
            }
            Some(COLON) if self.next_token_is(IDENT) => self.ann_tag(end),
            Some(IDENT) if self.token_str(self.pos) == ".." => self.wrap(TYPE_OTHER_TAGS),
            Some(IDENT)
                if self
                    .token_str(self.pos)
                    .strip_prefix("..")
                    .is_some_and(|name| name.starts_with(|c: char| c.is_alphabetic())) =>
            {
                self.wrap(TYPE_ROW)
            }
            Some(IDENT | NULL_KW) => {
                match self.token_str(self.pos) {
                    old @ ("frame" | "record" | "tuple")
                        if self.ann_next_significant(end) == Some(L_BRACE) =>
                    {
                        let new = match old {
                            "frame" => "DataFrame",
                            "record" => "Record",
                            _ => "Tuple",
                        };
                        self.error_here(format!("ry's own types are capitalized: write `{new}{{...}}`, not `{old}{{...}}`"));
                        // Inside `ERROR`, lowering reads the type as unknown, so the one finding is not
                        // followed by mismatches against a type the user did not mean.
                        self.start(ERROR);
                        self.ann_list_braces(end);
                        self.finish();
                    }
                    "list" if self.ann_next_significant(end) == Some(L_BRACKET) => {
                        self.ann_list_brackets(end);
                    }
                    // Inline, a body may follow a return type, so `list {` and `fn (` with a
                    // space start the body; only the hugging spelling is the type.
                    "list" | "DataFrame" | "LazyFrame" | "GroupBy" | "LazyGroupBy"
                    | "data.table" | "data.frame" | "Record" | "Tuple" | "environment"
                        if self.ann_next_significant(end) == Some(L_BRACE)
                            && (!self.inline_type || self.next_token_is(L_BRACE)) =>
                    {
                        self.ann_list_braces(end);
                    }
                    "fn" if self.ann_next_significant(end) == Some(L_PAREN)
                        && (!self.inline_type || self.next_token_is(L_PAREN)) =>
                    {
                        self.ann_function_type(end);
                    }
                    _ if self
                        .ann_peek(self.pos + 1, end, self.ann_crosses_lines())
                        .is_some_and(|(kind, at)| {
                            kind == L_BRACKET && !self.ann_bracket_is_suffix(at, end)
                        }) =>
                    {
                        let name = self.token_str(self.pos).to_owned();
                        self.wrap(TYPE_REF);
                        self.ann_trivia(end);
                        let start = self.token_range(self.pos).start();
                        // `Box[integer]` reads like R indexing, but only `list` takes its element
                        // type in square brackets. One finding covers the bracket, and `ERROR`
                        // keeps the block from typing the binding with half a type.
                        self.start(ERROR);
                        let mut depth = 0usize;
                        let mut close = start;
                        while self.pos < end && !self.at(NEWLINE) {
                            match self.current() {
                                Some(L_BRACKET) => depth += 1,
                                Some(R_BRACKET) => depth = depth.saturating_sub(1),
                                _ => {}
                            }
                            close = self.token_range(self.pos).end();
                            self.bump();
                            if depth == 0 {
                                break;
                            }
                        }
                        self.finish();
                        self.error_at(
                            TextRange::new(start, close),
                            format!("type arguments go in angle brackets, as `{name}<...>`. Only `list` takes its element type in square brackets"),
                        );
                    }
                    _ => {
                        if self.ann_next_significant(end) == Some(LESS) {
                            self.start(TYPE_APPLY);
                            self.wrap(NAME);
                            self.ann_trivia(end);
                            self.ann_type_arg_list(end);
                            self.finish();
                        } else {
                            self.wrap(TYPE_REF);
                        }
                    }
                }
            }
            _ => {
                self.error_expected("a type");
                return;
            }
        }
        loop {
            self.ann_trivia(end);
            if !self.ann_at(L_BRACKET, end) {
                break;
            }
            if !self.ann_bracket_is_suffix(self.pos, end) {
                break;
            }
            self.start_at(checkpoint, TYPE_VECTOR);
            self.bump();
            self.ann_trivia(end);
            if matches!(self.current(), Some(IDENT)) {
                self.bump();
                self.ann_trivia(end);
            }
            if self.ann_at(R_BRACKET, end) {
                self.bump();
            }
            self.finish();
        }
    }

    /// Whether the `[` at `bracket` opens a vector suffix, `T[]` or `T[named]`.
    fn ann_bracket_is_suffix(&self, bracket: usize, end: usize) -> bool {
        match self.ann_peek(bracket + 1, end, true) {
            Some((R_BRACKET, _)) => true,
            Some((IDENT, ident_pos)) => {
                self.token_str(ident_pos) == "named"
                    && matches!(
                        self.ann_peek(ident_pos + 1, end, true),
                        Some((R_BRACKET, _))
                    )
            }
            _ => false,
        }
    }

    /// Nothing but trivia stands before the current token on its line.
    fn at_line_start(&self) -> bool {
        self.tokens[..self.pos]
            .iter()
            .rev()
            .find(|token| !matches!(token.kind, WHITESPACE | COMMENT))
            .is_none_or(|token| matches!(token.kind, NEWLINE | SEMICOLON))
    }

    /// Nothing but trivia, `;` and `#:` comments stands between a `{` and the current token.
    fn right_after_open_brace(&self) -> bool {
        let mut crossed_line = false;
        let mut found = None;
        for token in self.tokens[..self.pos].iter().rev() {
            match token.kind {
                NEWLINE if found.is_some() => break,
                NEWLINE => crossed_line = true,
                // What stood after the marker is a comment's text.
                ANNOTATION_MARKER => found = None,
                WHITESPACE | COMMENT | SEMICOLON => {}
                kind => {
                    found = found.or(Some(kind));
                    if !crossed_line {
                        break;
                    }
                }
            }
        }
        found == Some(L_BRACE)
    }

    /// The token right after the current one, with no trivia between.
    fn next_token_is(&self, kind: SyntaxKind) -> bool {
        self.kind_at(self.pos + 1) == Some(kind)
    }

    fn ann_next_significant(&self, end: usize) -> Option<SyntaxKind> {
        self.ann_peek(self.pos + 1, end, self.ann_crosses_lines())
            .map(|(kind, _)| kind)
    }

    /// Whether [`Parser::ann_trivia`] skips a line break here.
    fn ann_crosses_lines(&self) -> bool {
        !self.inline_type || !self.inline_newlines_significant()
    }

    /// The first token at or after `pos` that [`Parser::ann_trivia`] stops on. Inside a `#:`
    /// region a later line's marker is trivia, while an inline type has no place for a `#:`.
    fn ann_peek(
        &self,
        mut pos: usize,
        end: usize,
        across_newlines: bool,
    ) -> Option<(SyntaxKind, usize)> {
        while pos < end {
            match self.kind_at(pos)? {
                WHITESPACE | COMMENT => pos += 1,
                NEWLINE if across_newlines => pos += 1,
                ANNOTATION_MARKER if !self.inline_type => pos += 1,
                kind => return Some((kind, pos)),
            }
        }
        None
    }

    fn ann_type_arg_list(&mut self, end: usize) {
        self.start(TYPE_ARG_LIST);
        debug_assert!(self.at(LESS));
        self.bump();
        let mut arguments = 0;
        loop {
            self.ann_trivia(end);
            match self.current() {
                // An empty list is left to the arity check, which names the
                // expected count.
                Some(GREATER) if self.pos < end => {
                    if arguments > 0 {
                        self.error_here("expected a type in the type argument list");
                    }
                    self.bump();
                    break;
                }
                _ if self.pos >= end => {
                    self.error_here("expected `>` to close the type argument list");
                    break;
                }
                _ => {
                    self.ann_type(end, false);
                    arguments += 1;
                    self.ann_trivia(end);
                    if self.ann_at(COMMA, end) {
                        self.bump();
                    } else if self.ann_at(GREATER, end) {
                        self.bump();
                        break;
                    } else {
                        self.error_here("expected `,` or `>` in the type argument list");
                        break;
                    }
                }
            }
        }
        self.finish();
    }

    fn ann_list_brackets(&mut self, end: usize) {
        self.start(TYPE_LIST);
        self.wrap(NAME);
        self.ann_trivia(end);
        debug_assert!(self.at(L_BRACKET));
        let open_range = self.token_range(self.pos);
        self.bump();
        self.ann_trivia(end);
        if self.ann_at(IDENT, end)
            && self.token_str(self.pos) == "named"
            && self.ann_next_significant(end) == Some(COLON)
        {
            self.bump();
            self.ann_trivia(end);
            self.bump();
            self.ann_trivia(end);
        }
        self.ann_type(end, false);
        self.ann_trivia(end);
        if self.ann_at(R_BRACKET, end) {
            self.bump();
        } else {
            self.error_unclosed(
                open_range,
                "unclosed `[` in this list type; expected a matching `]`",
            );
        }
        self.finish();
    }

    fn ann_list_braces(&mut self, end: usize) {
        let checkpoint = self.checkpoint();
        let noun = match self.token_str(self.pos) {
            "DataFrame" => "DataFrame type",
            "LazyFrame" => "LazyFrame type",
            "GroupBy" | "LazyGroupBy" => "GroupBy type",
            "data.table" => "data.table type",
            "data.frame" => "data.frame type",
            "Record" => "Record type",
            "Tuple" => "Tuple type",
            "environment" => "environment type",
            _ => "list type",
        };
        self.wrap(NAME);
        self.ann_trivia(end);
        debug_assert!(self.at(L_BRACE));
        let open_range = self.token_range(self.pos);
        self.bump();
        let mut is_record = None;
        loop {
            self.ann_trivia(end);
            if self.ann_at(R_BRACE, end) {
                self.bump();
                break;
            }
            if self.pos >= end {
                self.error_unclosed(
                    open_range,
                    format!("unclosed `{{` in this {noun}; expected a matching `}}`"),
                );
                break;
            }
            let named_field = self.ann_type_field_or_type(end);
            is_record.get_or_insert(named_field);
            self.ann_trivia(end);
            // `GroupBy{g: character[]; x: double[]}` lists the group keys before the `;`.
            if self.ann_at(COMMA, end) || (noun == "GroupBy type" && self.ann_at(SEMICOLON, end)) {
                self.bump();
            } else if self.ann_at(R_BRACE, end) {
                self.bump();
                break;
            } else {
                self.error_here(format!("expected `,` or `}}` in this {noun}"));
                break;
            }
        }
        self.start_at(
            checkpoint,
            if is_record == Some(true) {
                TYPE_RECORD
            } else {
                TYPE_TUPLE
            },
        );
        self.finish();
    }

    fn ann_type_field_or_type(&mut self, end: usize) -> bool {
        if matches!(self.current(), Some(IDENT)) && self.ann_next_significant(end) == Some(COLON) {
            self.start(TYPE_FIELD);
            self.wrap(NAME);
            self.ann_trivia(end);
            self.bump();
            self.ann_trivia(end);
            self.ann_type(end, false);
            self.finish();
            true
        } else {
            self.ann_type(end, false);
            false
        }
    }

    /// `:Name` or `:Name(payload)`. The `(` must hug the name, so an inline return type `-> :A`
    /// can be followed by a parenthesized body.
    fn ann_tag(&mut self, end: usize) {
        self.start(TYPE_TAG);
        self.bump();
        self.wrap(NAME);
        if self.ann_at(L_PAREN, end) {
            self.start(TYPE_TAG_PAYLOAD);
            let open_range = self.token_range(self.pos);
            self.bump();
            let mut items = 0usize;
            loop {
                self.ann_trivia(end);
                if self.ann_at(R_PAREN, end) {
                    self.bump();
                    break;
                }
                if self.pos >= end {
                    self.error_unclosed(
                        open_range,
                        "unclosed `(` in this tag type; expected a matching `)`",
                    );
                    break;
                }
                items += 1;
                self.ann_type_field_or_type(end);
                self.ann_trivia(end);
                if self.ann_at(COMMA, end) {
                    self.bump();
                } else if self.ann_at(R_PAREN, end) {
                    self.bump();
                    break;
                } else {
                    self.error_here("expected `,` or `)` in this tag type");
                    break;
                }
            }
            if items == 0 {
                self.error_here(
                    "a tag type without a payload is written without parentheses, as in `:None`",
                );
            }
            self.finish();
        }
        self.finish();
    }

    fn ann_function_type(&mut self, end: usize) {
        self.start(TYPE_FUNCTION);
        self.wrap(NAME);
        self.ann_trivia(end);
        debug_assert!(self.at(L_PAREN));
        self.start(TYPE_PARAMETER_LIST);
        let open_range = self.token_range(self.pos);
        self.bump();
        loop {
            self.ann_trivia(end);
            if self.ann_at(R_PAREN, end) {
                self.bump();
                break;
            }
            if self.pos >= end {
                self.error_unclosed(
                    open_range,
                    "unclosed `(` in this function type; expected a matching `)`",
                );
                break;
            }
            self.ann_function_parameter(end);
            self.ann_trivia(end);
            if self.ann_at(COMMA, end) {
                self.bump();
            } else if self.ann_at(R_PAREN, end) {
                self.bump();
                break;
            } else {
                self.error_here("expected `,` or `)` in this function type's parameters");
                break;
            }
        }
        self.finish();
        self.ann_trivia(end);
        if self.ann_at(MINUS_GREATER, end) {
            self.bump();
            self.ann_trivia(end);
            if self.pos < end {
                self.ann_type(end, false);
            } else {
                self.error_here("expected a return type after `->`");
            }
        }
        self.finish();
    }

    fn ann_function_parameter(&mut self, end: usize) {
        self.start(TYPE_PARAMETER);
        match self.current() {
            Some(DOTS) => {
                self.bump();
                if self.ann_at(IDENT, end) && self.adjacent(self.pos) {
                    self.wrap(NAME);
                }
                self.ann_trivia(end);
                if self.ann_at(COLON, end) {
                    self.bump();
                    self.ann_trivia(end);
                    self.ann_type(end, false);
                }
            }
            Some(L_BRACKET) => {
                self.bump();
                self.ann_trivia(end);
                let mut malformed = false;
                if self.ann_at(IDENT, end) {
                    self.wrap(NAME);
                } else {
                    self.error_here("expected `[name]: TYPE` for an optional parameter");
                    malformed = true;
                }
                self.ann_trivia(end);
                if self.ann_at(R_BRACKET, end) {
                    self.bump();
                } else {
                    self.error_here("expected `]` after the optional parameter name");
                    malformed = true;
                }
                self.ann_trivia(end);
                if self.ann_at(COLON, end) {
                    self.bump();
                    self.ann_trivia(end);
                    self.ann_type(end, false);
                } else {
                    self.error_here("expected `:` after `[name]` in an optional parameter");
                    malformed = true;
                }
                // `[character]` reads as a parameter named `character` with no type, which
                // the checker would then blame as a name the function lacks.
                if malformed {
                    self.start(ERROR);
                    self.finish();
                }
            }
            Some(IDENT) if self.ann_next_significant(end) == Some(COLON) => {
                self.wrap(NAME);
                self.ann_trivia(end);
                self.bump();
                self.ann_trivia(end);
                self.ann_type(end, false);
            }
            _ => self.ann_type(end, false),
        }
        self.finish();
    }

    fn source_file(&mut self) {
        self.start(SOURCE_FILE);
        self.statements(None);
        if self.pos < self.tokens.len() {
            self.recover_to_pos(self.tokens.len());
        }
        self.finish();
    }

    fn statements(&mut self, terminator: Option<SyntaxKind>) {
        loop {
            // A statement that read past the token it stops on, or read the end of the text,
            // depends on what follows: the splice reparse shares a statement only up to a line
            // break none of them read across.
            if terminator.is_none()
                && let Some(start) = self.statement_start.take()
            {
                self.record_lookahead(start);
            }
            self.eat_trivia(true);
            self.statement_had_lexer_error = false;
            self.statement_left_group_open = false;
            match self.current() {
                Some(SEMICOLON) => {
                    // R's grammar lets a `;` stand alone inside braces, but at the top level
                    // one must end an expression.
                    if terminator.is_none() {
                        let reported = self.errors.len();
                        self.error_here("this `;` ends no statement; remove it");
                        if let Some(error) = self.errors.get_mut(reported) {
                            error.unexpected = Unexpected::Classed(Classed::EmptyStatement);
                        }
                    }
                    self.bump();
                    continue;
                }
                None => return,
                Some(kind) if Some(kind) == terminator => return,
                _ => {}
            }
            if terminator.is_none() {
                self.statement_start = Some(self.pos);
                self.examined.set(self.pos);
            }

            // GNU R's lexer skips the line break after a lambda's `\` only where it skips one
            // before it, which at a statement start is right after `{`.
            if self.at(BACKSLASH) && !self.right_after_open_brace() {
                self.lambda_on_one_line = Some(self.pos);
            }
            let statement_start = self.pos;
            if !self.statement(0) {
                match self.current() {
                    Some(ELSE_KW) => self.error_here(
                        "unexpected `else`: it must stay on the same line as the `if` branch it belongs to (or the `if` must be inside braces)",
                    ),
                    Some(R_BRACE) if terminator.is_none() => {
                        self.error_here("unmatched `}`: no `{` is open here")
                    }
                    _ => {
                        self.error_expected("a statement");
                    }
                }
                self.recover_to_statement_boundary(terminator);
                if self.at(SEMICOLON) {
                    self.bump();
                }
                continue;
            }

            self.eat_trivia(false);
            match self.current() {
                None | Some(NEWLINE) => {}
                Some(SEMICOLON) => self.bump(),
                Some(kind) if Some(kind) == terminator => {}
                Some(_) if self.statement_left_group_open => continue,
                Some(kind) => {
                    if kind != ERROR_TOKEN && !self.statement_had_lexer_error {
                        if self.statement_ends_with_bare_return(statement_start)
                            && starts_expression(kind)
                        {
                            self.error_here("`return` needs parentheses: `return(x)`");
                        } else {
                            let description = self.describe_current();
                            self.error_here(format!(
                                "unexpected {description} after this expression; expected a newline or `;`"
                            ));
                        }
                    }
                    self.recover_to_statement_boundary(terminator);
                    if self.at(SEMICOLON) {
                        self.bump();
                    }
                }
            }
        }
    }

    /// `return x`: `return` reads like a keyword but is a function in R. Reached
    /// through an access operator (`x$return`) it is an ordinary name.
    fn statement_ends_with_bare_return(&self, start: usize) -> bool {
        let mut significant = (start..self.pos)
            .filter(|&index| {
                self.tokens
                    .get(index)
                    .is_some_and(|token| !matches!(token.kind, WHITESPACE | COMMENT | NEWLINE))
            })
            .rev();
        let Some(last) = significant.next() else {
            return false;
        };
        let before = significant.next().and_then(|index| self.tokens.get(index));
        self.tokens
            .get(last)
            .is_some_and(|token| token.kind == IDENT)
            && self.token_str(last) == "return"
            && !before.is_some_and(|token| matches!(token.kind, DOLLAR | AT | COLON2 | COLON3))
    }

    fn recover_until(&mut self, stop: impl Fn(SyntaxKind) -> bool) {
        self.start(ERROR);
        while let Some(kind) = self.current() {
            if stop(kind) {
                break;
            }
            self.bump();
        }
        self.finish();
    }

    fn recover_to_pos(&mut self, target: usize) {
        self.start(ERROR);
        while self.pos < target {
            self.bump();
        }
        self.finish();
    }

    fn recover_to_statement_boundary(&mut self, terminator: Option<SyntaxKind>) {
        self.recover_until(|kind| matches!(kind, NEWLINE | SEMICOLON) || Some(kind) == terminator);
    }

    /// A statement is an expression, or an annotated binding `name: TYPE <- value`.
    /// R reads that binding as `` `:<-` `` on `name:TYPE`, a replacement function
    /// base R does not define, so no working R program has this shape.
    fn statement(&mut self, min_bp: u8) -> bool {
        if self.type_definition_ahead() {
            self.type_definition();
            return true;
        }
        let Some(assignment) = self.annotated_binding_ahead() else {
            return self.assignable(min_bp);
        };
        if self.depth >= MAX_DEPTH {
            self.error_here("expression nesting is too deep");
            return false;
        }
        self.depth += 1;
        let checkpoint = self.checkpoint();
        self.wrap(NAME);
        while self.at(WHITESPACE) {
            self.bump();
        }
        self.start(TYPE_ASCRIPTION);
        self.bump();
        self.inline_type(|parser, end| {
            if parser.at(AT) {
                parser.inline_directive(end);
            } else {
                parser.ann_type(end, false);
            }
        });
        let mut next = self.pos;
        while self
            .tokens
            .get(next)
            .is_some_and(|token| token.kind == WHITESPACE)
        {
            next += 1;
        }
        if next < assignment {
            while self.at(WHITESPACE) {
                self.bump();
            }
            if !self.annotation_reported {
                let found = self.describe_current();
                self.error_here(format!(
                    "unexpected {found} in this type annotation; expected `<-` after the type"
                ));
            }
            self.recover_to_pos(assignment);
        }
        self.finish();
        let outer = std::mem::replace(&mut self.equals_assigns, true);
        self.operators(checkpoint, min_bp, false);
        self.equals_assigns = outer;
        self.depth -= 1;
        true
    }

    /// An expression where a statement can stand, so that `=` assigns.
    fn assignable(&mut self, min_bp: u8) -> bool {
        let outer = std::mem::replace(&mut self.equals_assigns, true);
        let produced = self.expression(min_bp);
        self.equals_assigns = outer;
        produced
    }

    /// An expression where only a value can stand, such as a condition or an argument.
    fn value(&mut self) -> bool {
        let outer = std::mem::replace(&mut self.equals_assigns, false);
        let produced = self.expression(0);
        self.equals_assigns = outer;
        produced
    }

    /// The position of the `<-` or `=` closing an annotated binding that starts
    /// here. The type is scanned shallowly: the grammar reports its own errors once
    /// the statement is committed to being a binding.
    fn annotated_binding_ahead(&self) -> Option<usize> {
        if !self.at(IDENT) {
            return None;
        }
        let kind_at = |pos: usize| self.kind_at(pos);
        let mut pos = self.pos + 1;
        while kind_at(pos) == Some(WHITESPACE) {
            pos += 1;
        }
        if kind_at(pos) != Some(COLON) {
            return None;
        }
        pos += 1;
        // `<` and `>` are also R's comparisons, so only a real bracket lets the type run
        // past a line break: `x:y < z` on one line and `a > b <- 1` on the next stay two
        // statements.
        let mut depth = 0u32;
        let mut angles = 0u32;
        let mut after_pipe = false;
        loop {
            let kind = kind_at(pos)?;
            match kind {
                WHITESPACE | COMMENT => {}
                NEWLINE
                    if depth > 0
                        || after_pipe
                        || matches!(self.peek_significant(pos + 1, true), Some((PIPE, _))) => {}
                // A coercion directive: `@` and the adjacent words of its name.
                AT => {
                    while kind_at(pos + 1).is_some_and(|next| {
                        (next == IDENT || next == MINUS || next.is_keyword())
                            && self.adjacent(pos + 1)
                    }) {
                        pos += 1;
                    }
                }
                L_PAREN | L_BRACKET | L_BRACE => depth += 1,
                R_PAREN | R_BRACKET | R_BRACE => depth = depth.checked_sub(1)?,
                LESS => angles += 1,
                GREATER => angles = angles.checked_sub(1)?,
                LESS_MINUS | EQ if depth == 0 && angles == 0 => return Some(pos),
                IDENT | NULL_KW | PIPE | COMMA | COLON | MINUS_GREATER | DOTS => {}
                // Inside braces a `;` parts a `GroupBy` type's keys from its other columns.
                SEMICOLON if depth > 0 => {}
                _ => return None,
            }
            if !matches!(kind, WHITESPACE | COMMENT | NEWLINE) {
                after_pipe = kind == PIPE;
            }
            pos += 1;
        }
    }

    /// `type Name`, `alias Name` or `opaque Name` at the start of a statement: two names side
    /// by side on one line are a syntax error in R, so code that uses these words as ordinary
    /// names never has this shape.
    fn type_definition_ahead(&self) -> bool {
        if !self.at(IDENT) || !is_definition_keyword(self.token_str(self.pos)) {
            return false;
        }
        let kind_at = |pos: usize| self.kind_at(pos);
        let mut pos = self.pos + 1;
        if kind_at(pos) != Some(WHITESPACE) {
            return false;
        }
        while kind_at(pos) == Some(WHITESPACE) {
            pos += 1;
        }
        kind_at(pos) == Some(IDENT)
    }

    /// `type Name<T> = TYPE`, `alias Name = TYPE` or `opaque Name = TYPE`, the inline
    /// spelling of a `#: @type`, `#: @alias` or `#: @opaque` block.
    fn type_definition(&mut self) {
        self.start(TYPE_DEFINITION);
        let keyword = self.token_str(self.pos).to_owned();
        self.bump();
        self.inline_type(|parser, end| {
            parser.wrap(NAME);
            parser.ann_trivia(end);
            if parser.at(LESS) {
                parser.ann_binder_list(end);
                parser.ann_trivia(end);
            }
            if parser.at(EQ) {
                parser.bump();
                parser.ann_trivia_continuing(end);
                if parser.at(NEWLINE) || parser.current().is_none() {
                    parser.error_expected("a type after `=`");
                } else {
                    parser.ann_type(end, false);
                }
            } else {
                let found = parser.describe_current();
                parser.error_here(format!(
                    "expected `=` after the type name, found {found}; a definition reads `{keyword} Name = TYPE`"
                ));
                parser.start(ERROR);
                while !matches!(parser.current(), None | Some(NEWLINE | SEMICOLON)) {
                    parser.bump();
                }
                parser.finish();
            }
        });
        // Erasure turns the definition into a `#:` line comment, which would swallow
        // whatever follows it on the line.
        // A `}` ends a definition nested in a block, which is reported as nested instead.
        if let Some((kind, pos)) = self.peek_significant(self.pos, false)
            && !matches!(kind, NEWLINE | R_BRACE)
        {
            self.error_at(
                self.token_range(pos),
                format!(
                    "expected the end of the line after a type definition, found {}",
                    kind.display()
                ),
            );
        }
        self.finish();
    }

    /// A coercion directive on an annotated binding: `@trust`, `@if-unknown` or
    /// `@new`, followed by its type.
    fn inline_directive(&mut self, end: usize) {
        let mut name = String::new();
        let mut pos = self.pos + 1;
        while pos < self.tokens.len()
            && self.adjacent(pos)
            && self
                .kind_at(pos)
                .is_some_and(|kind| matches!(kind, IDENT | MINUS) || kind.is_keyword())
        {
            name.push_str(self.token_str(pos));
            pos += 1;
        }
        if matches!(name.as_str(), "trust" | "if-unknown" | "new") {
            self.ann_directive(end);
            return;
        }
        let message = if name.is_empty() {
            "expected a directive name right after `@`, as in `@trust`".to_owned()
        } else {
            format!(
                "`@{name}` cannot annotate a binding; only `@trust`, `@if-unknown` and `@new` can"
            )
        };
        // `@ trust` is one mistake: take the spaced-off name into the error, so it is not
        // read as a type as well.
        let mut pos = pos.max(self.pos + 1);
        if name.is_empty() {
            while self
                .tokens
                .get(pos)
                .is_some_and(|token| token.kind == WHITESPACE)
            {
                pos += 1;
            }
            let word_start = pos;
            while pos < self.tokens.len()
                && (pos == word_start || self.adjacent(pos))
                && self
                    .kind_at(pos)
                    .is_some_and(|kind| matches!(kind, IDENT | MINUS) || kind.is_keyword())
            {
                pos += 1;
            }
            if pos == word_start {
                pos = self.pos + 1;
            }
        }
        let range = TextRange::new(
            self.token_range(self.pos).start(),
            self.token_range(pos.saturating_sub(1)).end(),
        );
        self.error_at(range, message);
        self.recover_to_pos(pos);
        self.ann_trivia(end);
        self.ann_type(end, false);
    }

    /// Runs type grammar on R's token stream: errors are R syntax errors, and
    /// trivia follows R's newline rules.
    fn inline_type(&mut self, parse: impl FnOnce(&mut Self, usize)) {
        let saved = (self.inline_type, self.type_region, self.type_brackets);
        self.inline_type = true;
        self.type_brackets = 0;
        self.type_region = true;
        self.annotation_reported = false;
        self.annotation_unclosed_reported = false;
        let end = self.tokens.len();
        self.ann_trivia(end);
        parse(self, end);
        // Trivia after the type was never emitted: hand it back to R's grammar.
        if let Some(start) = self.deferred_trivia.take() {
            self.examine(self.pos);
            self.pos = start;
        }
        (self.inline_type, self.type_region, self.type_brackets) = saved;
    }

    /// Returns false, consuming nothing, when no expression starts here; the
    /// caller reports the context-specific error.
    fn expression(&mut self, min_bp: u8) -> bool {
        if self.depth >= MAX_DEPTH {
            self.error_here("expression nesting is too deep");
            return false;
        }
        self.depth += 1;
        let produced = self.expression_inner(min_bp);
        self.depth -= 1;
        produced
    }

    fn expression_inner(&mut self, min_bp: u8) -> bool {
        let checkpoint = self.checkpoint();
        let start = self.pos;
        let may_name = matches!(
            self.current(),
            Some(IDENT | DOTS | DOTDOTI | STRING | RAW_STRING)
        );
        if !self.primary() {
            return false;
        }
        self.operators(checkpoint, min_bp, may_name && self.pos == start + 1);
        true
    }

    /// The postfix and infix operators applying to the operand that starts at
    /// `checkpoint`. `names_package` tells that the operand is a lone name or string, the only
    /// thing that can stand before `::`.
    fn operators(&mut self, checkpoint: Checkpoint, min_bp: u8, mut names_package: bool) {
        let mut after_comparison = false;
        loop {
            self.eat_trivia(false);
            let Some(kind) = self.current() else { break };
            let names_package = std::mem::take(&mut names_package);
            match kind {
                L_PAREN if CALL_BP >= min_bp => {
                    self.start_at(checkpoint, CALL_EXPR);
                    self.argument_list(L_PAREN);
                    self.finish();
                }
                L_BRACKET if CALL_BP >= min_bp => {
                    self.start_at(checkpoint, SUBSET_EXPR);
                    self.argument_list(L_BRACKET);
                    self.finish();
                }
                L_BRACKET2 if CALL_BP >= min_bp => {
                    self.start_at(checkpoint, SUBSET2_EXPR);
                    self.argument_list(L_BRACKET2);
                    self.finish();
                }
                DOLLAR | AT if FIELD_BP >= min_bp => {
                    let node = if kind == DOLLAR { DOLLAR_EXPR } else { AT_EXPR };
                    self.start_at(checkpoint, node);
                    self.bump();
                    self.eat_trivia(true);
                    self.field_name(kind);
                    self.finish();
                }
                COLON2 | COLON3 if NAMESPACE_BP >= min_bp => {
                    self.start_at(checkpoint, NAMESPACE_EXPR);
                    if !names_package {
                        self.error_here(format!(
                            "{} takes the name of a package on its left",
                            kind.display()
                        ));
                    }
                    self.bump();
                    // GNU R ends the statement at a line break after `::`.
                    self.eat_trivia(false);
                    self.field_name(kind);
                    self.finish();
                }
                _ => {
                    let Some((left_bp, right_bp)) = infix_binding_power(kind) else {
                        break;
                    };
                    if left_bp < min_bp {
                        break;
                    }
                    self.start_at(checkpoint, BINARY_EXPR);
                    let operator_range = self.token_range(self.pos);
                    let operator = self.describe_current();
                    // Comparisons are R's only operators without an associativity.
                    if after_comparison && left_bp == COMPARE_BP {
                        self.error_at(
                            operator_range,
                            "comparisons can't be chained; join them with `&&` or put \
                             parentheses around one",
                        );
                    }
                    after_comparison = left_bp == COMPARE_BP;
                    let misplaced = kind == EQ && !self.equals_assigns;
                    if misplaced {
                        self.error_at(
                            operator_range,
                            "`=` can't assign here; use `==` to compare or `<-` to assign",
                        );
                    }
                    self.bump();
                    self.eat_trivia(true);
                    // One mistake, one finding: `=` associates to the right, so the operand holds
                    // the rest of a chain.
                    let produced = match misplaced {
                        true => self.assignable(right_bp),
                        false => self.expression(right_bp),
                    };
                    if !produced && !misplaced {
                        self.error_at(
                            operator_range,
                            format!("expected an expression after {operator}"),
                        );
                    }
                    self.finish();
                }
            }
        }
    }

    fn field_name(&mut self, operator: SyntaxKind) {
        match self.current() {
            Some(IDENT | DOTS | DOTDOTI) => self.wrap(NAME),
            Some(STRING | RAW_STRING) => self.wrap(LITERAL),
            // R skips line breaks after `$` and `@` and inside `(` and `[`, so only a `::`
            // outside them can stand before one.
            Some(NEWLINE) | None
                if !matches!(operator, DOLLAR | AT) && self.newlines_significant() =>
            {
                self.error_at_line_break(format!(
                    "expected a name after {}, found end of line",
                    operator.display()
                ));
            }
            _ => {
                self.error_expected(&format!("a name after {}", operator.display()));
            }
        }
    }

    fn primary(&mut self) -> bool {
        let Some(kind) = self.current() else {
            return false;
        };
        match kind {
            IDENT if self.token_str(self.pos) == "match" && self.match_ahead() => {
                self.match_expr();
            }
            IDENT if self.token_str(self.pos) == "try" && self.try_ahead() => self.try_expr(),
            IDENT | DOTS | DOTDOTI | UNDERSCORE => self.wrap(NAME),
            COLON if self.next_token_is(IDENT) => self.tag_expr(),
            AT if self.pure_marker_ahead() => self.function_def(),
            // `obj@slot` broken across lines stays R's own syntax error: at a line start only
            // `@Name(` or `@Name<` reads as a constructor, while after an operator a bare
            // `@Name` is one being typed.
            AT if self.next_token_is(IDENT)
                && (matches!(self.kind_at(self.pos + 2), Some(L_PAREN | LESS))
                    || !self.at_line_start()) =>
            {
                self.new_expr()
            }
            L_PAREN if self.literal_ahead() => self.collection_literal(),
            L_BRACKET => self.array_literal(),
            L_BRACKET2 => {
                self.split_double_bracket();
                self.array_literal();
            }
            ERROR_TOKEN => {
                self.statement_had_lexer_error = true;
                self.wrap(ERROR);
            }
            INTEGER | DOUBLE | COMPLEX | SUFFIXED_NUMBER | STRING | RAW_STRING => {
                self.wrap(LITERAL)
            }
            FSTRING_START => self.fstring(),
            MINUS | PLUS => self.unary(UNARY_SIGN_BP),
            BANG => self.unary(UNARY_NOT_BP),
            TILDE => self.unary(TILDE_BP + 1),
            QUESTION => self.unary(HELP_BP + 1),
            L_PAREN => {
                self.start(PAREN_EXPR);
                let open_range = self.token_range(self.pos);
                self.open_group();
                self.bump();
                self.eat_trivia(true);
                if !self.assignable(0) {
                    self.error_expected("an expression inside `(`");
                }
                self.eat_trivia(true);
                self.end_group();
                if self.at(R_PAREN) {
                    self.bump();
                } else {
                    self.error_unclosed(open_range, "unclosed `(`; expected a matching `)`");
                }
                self.finish();
            }
            L_BRACE => {
                self.start(BRACE_EXPR);
                let open_range = self.token_range(self.pos);
                self.groups.push(0);
                self.bump();
                self.statements(Some(R_BRACE));
                self.groups.pop();
                if self.at(R_BRACE) {
                    self.bump();
                } else {
                    self.error_unclosed(open_range, "unclosed `{`; expected a matching `}`");
                }
                self.finish();
            }
            IF_KW => self.if_expr(),
            FOR_KW => self.for_expr(),
            WHILE_KW => self.while_expr(),
            REPEAT_KW => {
                self.start(REPEAT_EXPR);
                self.bump();
                self.eat_trivia(true);
                if !self.statement(BODY_BP) {
                    self.error_here("expected a body after `repeat`");
                }
                self.finish();
            }
            FUNCTION_KW | BACKSLASH => self.function_def(),
            BREAK_KW => self.wrap(BREAK_EXPR),
            NEXT_KW => self.wrap(NEXT_EXPR),
            _ if (TRUE_KW..=NA_CHARACTER_KW).contains(&kind) => self.wrap(LITERAL),
            _ => return false,
        }
        true
    }

    /// `try NAME` or `try CALL`, with the name on the line of the `try`. R reads `try` followed by
    /// a name as two operands in a row, a syntax error, while `try(x)`, `try (x)`, `try -x`,
    /// `try[x]` and a `try` that ends its line keep their R meanings.
    fn try_ahead(&self) -> bool {
        let kind_at = |pos: usize| self.kind_at(pos);
        kind_at(self.pos + 1) == Some(WHITESPACE) && kind_at(self.pos + 2) == Some(IDENT)
    }

    /// The operand is the name with its postfix chain (calls, indexing, `$`, `@` and `::`), so
    /// `try f(x)$y` propagates from `f(x)$y`, while `try f(x) + 1` adds to the unwrapped value.
    fn try_expr(&mut self) {
        self.start(TRY_EXPR);
        self.bump();
        self.eat_trivia(false);
        let checkpoint = self.checkpoint();
        if self.primary() {
            self.operators(checkpoint, FIELD_BP, true);
        }
        self.finish();
    }

    fn fstring(&mut self) {
        self.start(FSTRING);
        self.bump();
        loop {
            match self.current() {
                Some(FSTRING_TEXT) => self.bump(),
                Some(L_BRACE) => self.interpolation(),
                Some(FSTRING_END) => {
                    self.bump();
                    break;
                }
                // The lexer reports the missing quote.
                _ => break,
            }
        }
        self.finish();
    }

    fn interpolation(&mut self) {
        self.start(FSTRING_INTERPOLATION);
        let open_range = self.token_range(self.pos);
        self.open_group();
        self.bump();
        self.eat_trivia(true);
        if self.at(R_BRACE) {
            let range = TextRange::new(open_range.start(), self.token_range(self.pos).end());
            self.error_rule(
                range,
                "this interpolation is empty; write `{{` for a literal brace",
            );
        } else if !self.value() {
            self.error_expected("an expression inside the f-string's `{}`");
        }
        self.eat_trivia(true);
        if !matches!(self.current(), None | Some(R_BRACE | FSTRING_END)) {
            self.error_expected("`}` to close this interpolation");
            self.start(ERROR);
            // The lexer closes the interpolation at the first `}` its own braces leave
            // unmatched, so skipping balanced braces finds it.
            let mut depth = 0u32;
            while let Some(kind) = self.current() {
                match kind {
                    L_BRACE => depth += 1,
                    R_BRACE if depth == 0 => break,
                    R_BRACE => depth -= 1,
                    FSTRING_END if depth == 0 => break,
                    _ => {}
                }
                self.bump();
            }
            self.finish();
        }
        self.end_group();
        if self.at(R_BRACE) {
            self.bump();
        } else {
            self.error_unclosed(
                open_range,
                "unclosed `{` in this f-string; expected a matching `}`",
            );
        }
        self.finish();
    }

    fn unary(&mut self, right_bp: u8) {
        self.start(UNARY_EXPR);
        let operator = self.describe_current();
        let operator_range = self.token_range(self.pos);
        let asks_help = self.at(QUESTION);
        self.bump();
        self.eat_trivia(true);
        let produced = match asks_help {
            true => self.assignable(right_bp),
            false => self.expression(right_bp),
        };
        if !produced {
            self.error_at(
                operator_range,
                format!("expected an expression after {operator}"),
            );
        }
        self.finish();
    }

    fn if_expr(&mut self) {
        self.start(IF_EXPR);
        self.bump();
        self.eat_trivia(true);
        self.condition_parens("if");
        self.eat_trivia(true);
        // R ends the branch at a line break even inside `(` and `[`, where only `else`, a comma
        // or the closer can follow it.
        let enclosed = !self.newlines_significant();
        if enclosed {
            self.groups.push(0);
        }
        if !self.statement(BODY_BP) {
            self.error_expected("a branch after the `if` condition");
        }
        if enclosed {
            if self
                .peek_significant(self.pos, false)
                .is_some_and(|(kind, _)| kind == NEWLINE)
                && let Some((operator, _)) = self.peek_significant(self.pos, true)
                && (matches!(
                    operator,
                    L_PAREN | L_BRACKET | L_BRACKET2 | DOLLAR | AT | COLON2 | COLON3
                ) || infix_binding_power(operator).is_some())
            {
                self.eat_trivia(false);
                self.error_at_line_break(format!(
                    "a line break ends the branch of this `if`, so {} on the next line cannot \
                     continue it",
                    operator.display()
                ));
            }
            self.groups.pop();
        }
        let across = self.else_allowed_across_newline();
        if let Some((ELSE_KW, _)) = self.peek_significant(self.pos, across) {
            self.eat_trivia(across);
            debug_assert!(self.at(ELSE_KW));
            self.bump();
            self.eat_trivia(true);
            if !self.statement(BODY_BP) {
                self.error_expected("an expression after `else`");
            }
        }
        self.finish();
    }

    fn for_expr(&mut self) {
        self.start(FOR_EXPR);
        self.bump();
        self.eat_trivia(true);
        if self.at(L_PAREN) {
            let open_range = self.token_range(self.pos);
            self.open_group();
            self.bump();
            self.eat_trivia(true);
            if matches!(self.current(), Some(IDENT | DOTS | DOTDOTI)) {
                self.wrap(NAME);
            } else {
                self.error_expected("a loop variable after `for (`");
                // One mistake, one finding: a single token that stands in the variable's place
                // before `in` is skipped, so the rest of the head reads as written.
                let next = self.peek_significant(self.pos + 1, true);
                if !self.at(IN_KW) && matches!(next, Some((IN_KW, _))) {
                    self.start(ERROR);
                    self.bump();
                    self.finish();
                }
            }
            self.eat_trivia(true);
            if self.at(IN_KW) {
                self.bump();
            } else {
                self.error_expected("`in` in the `for` head");
            }
            self.eat_trivia(true);
            if !self.value() {
                self.error_expected("a sequence expression in the `for` head");
            }
            self.eat_trivia(true);
            self.end_group();
            if self.at(R_PAREN) {
                self.bump();
            } else {
                self.error_unclosed(
                    open_range,
                    "unclosed `(` in the `for` head; expected a matching `)`",
                );
            }
        } else {
            self.error_expected("`(` after `for`");
        }
        self.eat_trivia(true);
        if !self.statement(BODY_BP) {
            self.error_here("expected a body for the `for` loop");
        }
        self.finish();
    }

    fn while_expr(&mut self) {
        self.start(WHILE_EXPR);
        self.bump();
        self.eat_trivia(true);
        self.condition_parens("while");
        self.eat_trivia(true);
        if !self.statement(BODY_BP) {
            self.error_here("expected a body for the `while` loop");
        }
        self.finish();
    }

    fn condition_parens(&mut self, construct: &str) {
        if !self.at(L_PAREN) {
            self.error_expected(&format!("`(` after `{construct}`"));
            return;
        }
        let open_range = self.token_range(self.pos);
        self.open_group();
        self.bump();
        self.eat_trivia(true);
        if !self.value() {
            self.error_expected(&format!("a condition inside `{construct} (…)`"));
        }
        self.eat_trivia(true);
        self.end_group();
        if self.at(R_PAREN) {
            self.bump();
        } else {
            self.error_unclosed(
                open_range,
                format!("unclosed `(` in the `{construct}` condition; expected a matching `)`"),
            );
        }
    }

    /// `@pure` then, on the same line, `function` or `\`. R reads `@` only as slot access
    /// after an operand, so no R program has this shape.
    fn pure_marker_ahead(&self) -> bool {
        if !self.at(AT)
            || !self.next_token_is(IDENT)
            || !self.adjacent(self.pos + 1)
            || self.token_str(self.pos + 1) != "pure"
        {
            return false;
        }
        let mut pos = self.pos + 2;
        while self.kind_at(pos) == Some(WHITESPACE) {
            pos += 1;
        }
        matches!(self.kind_at(pos), Some(FUNCTION_KW | BACKSLASH))
    }

    fn function_def(&mut self) {
        self.start(FUNCTION_DEF);
        if self.at(AT) {
            self.start(PURE_MARKER);
            self.bump();
            self.bump();
            self.finish();
            self.eat_trivia(false);
        }
        let keyword_range = self.token_range(self.pos);
        let on_one_line = self.lambda_on_one_line == Some(self.pos);
        self.bump();
        self.eat_trivia(!on_one_line);
        let cut = on_one_line && matches!(self.current(), Some(NEWLINE) | None);
        if cut {
            self.error_at_line_break(
                "expected `(` on the same line as `\\`: R does not continue a lambda that starts a statement across a line break",
            );
            self.eat_trivia(true);
        }
        if self.at(LESS) {
            self.inline_type(|parser, end| parser.ann_binder_list(end));
            self.eat_trivia(true);
        }
        if self.at(L_PAREN) {
            self.parameter_list();
        } else if !cut {
            self.error_expected("`(` to open the parameter list");
        }
        self.eat_trivia(true);
        if self.at(MINUS_GREATER) {
            self.start(RETURN_TYPE);
            self.bump();
            self.inline_type(|parser, end| parser.ann_type(end, false));
            self.finish();
            self.eat_trivia(true);
        }
        // One mistake, one finding: a lambda cut at the end of the input is already reported.
        let reported = cut && self.current().is_none();
        if !self.statement(BODY_BP) && !self.statement_left_group_open && !reported {
            // Blamed on the keyword: where the body search stopped can be a
            // zero-width spot past the last statement.
            self.error_at(keyword_range, "expected a function body");
        }
        self.finish();
    }

    fn parameter_list(&mut self) {
        self.start(PARAMETER_LIST);
        let open_range = self.token_range(self.pos);
        self.open_group();
        self.bump();
        let mut after_comma = false;
        let mut seen_item = false;
        loop {
            self.eat_trivia(true);
            match self.current() {
                // R's grammar has no empty formal, so `function(x,)` is an error.
                Some(R_PAREN) if after_comma => {
                    self.error_expected("a parameter name after `,`");
                    break;
                }
                None | Some(R_PAREN) => break,
                // R's grammar reads a leading `,` as following an empty first formal, so the
                // error falls on the token after it, unless that is a name.
                Some(COMMA) if !seen_item => {
                    seen_item = true;
                    let comma = self.token_range(self.pos);
                    self.bump();
                    self.eat_trivia(true);
                    if matches!(self.current(), Some(IDENT | DOTS | DOTDOTI)) {
                        let reported = self.errors.len();
                        self.push_error(comma, "expected a parameter name, found `,`");
                        if let Some(error) = self.errors.get_mut(reported) {
                            error.incomplete = false;
                            error.unexpected = Unexpected::Classed(Classed::EmptyFirstFormal);
                        }
                    }
                    after_comma = true;
                }
                Some(IDENT | DOTS | DOTDOTI) => {
                    after_comma = false;
                    seen_item = true;
                    self.start(PARAMETER);
                    self.bump();
                    self.eat_trivia(true);
                    if self.at(COLON) {
                        self.start(TYPE_ASCRIPTION);
                        self.bump();
                        self.inline_type(|parser, end| parser.ann_type(end, false));
                        self.finish();
                        self.eat_trivia(true);
                    }
                    if self.at(EQ) {
                        self.bump();
                        self.eat_trivia(true);
                        match self.current() {
                            Some(COMMA | R_PAREN) | None => {
                                self.error_here("expected a default value after `=`");
                            }
                            _ => {
                                if !self.value() {
                                    self.error_here("expected a default value after `=`");
                                }
                            }
                        }
                    }
                    self.finish();
                    self.eat_trivia(true);
                    if self.at(COMMA) {
                        self.bump();
                        after_comma = true;
                    } else if self.crossed_line() && self.starts_new_statement() {
                        break;
                    } else if matches!(self.current(), Some(IDENT | DOTS | DOTDOTI)) {
                        self.error_at(self.separator_gap(), "missing `,` between these parameters");
                    } else if !matches!(self.current(), None | Some(R_PAREN)) {
                        self.error_expected("`,` or `)` in the parameter list");
                        self.recover_argument(R_PAREN);
                        if self.at(COMMA) {
                            self.bump();
                        }
                    }
                }
                _ => {
                    seen_item = true;
                    self.error_expected("a parameter name");
                    self.recover_argument(R_PAREN);
                    if self.at(COMMA) {
                        self.bump();
                    }
                }
            }
        }
        self.end_group();
        if self.at(R_PAREN) {
            self.bump();
        } else {
            self.error_unclosed(
                open_range,
                "unclosed `(`; expected `)` to close the parameter list",
            );
            self.statement_left_group_open = true;
        }
        self.finish();
    }

    fn argument_list(&mut self, open: SyntaxKind) {
        self.argument_list_items(open, None);
    }

    /// `items`, when given, receives the shape of every argument, which ry's literals validate.
    fn argument_list_items(&mut self, open: SyntaxKind, mut items: Option<&mut Vec<Item>>) {
        let spread_allowed = std::mem::take(&mut self.spread_allowed);
        self.start(ARGUMENT_LIST);
        let open_range = self.token_range(self.pos);
        self.open_group();
        self.bump();
        let closer = match open {
            L_PAREN => R_PAREN,
            _ => R_BRACKET,
        };
        let mut expect_argument = true;
        loop {
            self.eat_trivia(true);
            match self.current() {
                None => break,
                Some(kind) if kind == closer => break,
                Some(COMMA) => {
                    if expect_argument {
                        self.start(ARGUMENT);
                        self.finish();
                        if let Some(items) = items.as_deref_mut() {
                            items.push(Item {
                                kind: ItemKind::Empty,
                                range: TextRange::empty(self.token_range(self.pos).start()),
                            });
                        }
                    }
                    self.bump();
                    expect_argument = true;
                }
                Some(kind) => {
                    if !expect_argument {
                        if starts_expression(kind) {
                            // The opener was never closed; reading on would
                            // adopt every later statement as an argument.
                            if self.crossed_line() && self.starts_new_statement() {
                                break;
                            }
                            self.error_at(
                                self.separator_gap(),
                                "missing `,` between these arguments",
                            );
                            self.collected_argument(closer, items.as_deref_mut());
                            continue;
                        }
                        self.error_expected(&format!(
                            "`,` or {} in this argument list",
                            closer.display()
                        ));
                        self.recover_argument(closer);
                        continue;
                    }
                    match items.as_deref_mut() {
                        Some(items)
                            if spread_allowed && items.is_empty() && self.spread_ahead() =>
                        {
                            let range = self.token_range(self.pos);
                            self.wrap(RECORD_SPREAD);
                            items.push(Item {
                                kind: ItemKind::Spread,
                                range,
                            });
                        }
                        items => self.collected_argument(closer, items),
                    }
                    expect_argument = false;
                }
            }
        }
        self.end_group();
        if self.at(closer) {
            self.bump();
            if open == L_BRACKET2 {
                self.eat_trivia(true);
                if self.at(R_BRACKET) {
                    self.bump();
                } else {
                    self.error_at(open_range, "expected `]]` to close `[[`");
                }
            }
        } else {
            self.error_unclosed(
                open_range,
                format!(
                    "unclosed {}; expected {} to close it",
                    open.display(),
                    closer.display()
                ),
            );
            self.statement_left_group_open = true;
        }
        self.finish();
    }

    fn collected_argument(&mut self, closer: SyntaxKind, items: Option<&mut Vec<Item>>) {
        let Some(items) = items else {
            self.argument(closer);
            return;
        };
        let start = self.pos;
        let named = matches!(
            self.current(),
            Some(IDENT | STRING | RAW_STRING | DOTS | DOTDOTI | NULL_KW)
        ) && self
            .peek_significant(self.pos + 1, true)
            .is_some_and(|(kind, _)| kind == EQ);
        let dots = self.at(DOTS)
            && self
                .peek_significant(self.pos + 1, true)
                .is_none_or(|(kind, _)| kind == COMMA || kind == closer);
        self.argument(closer);
        let kind = if named {
            ItemKind::Named(unquoted(self.token_str(start)).to_owned())
        } else if dots {
            ItemKind::Dots
        } else {
            ItemKind::Positional
        };
        let range = if named {
            self.token_range(start)
        } else {
            self.range_from(start)
        };
        items.push(Item { kind, range });
    }

    /// The range from the token at `start` to the last significant token before the current one.
    fn range_from(&self, start: usize) -> TextRange {
        let end = (start..self.pos)
            .rev()
            .find(|&index| !matches!(self.tokens[index].kind, WHITESPACE | COMMENT | NEWLINE))
            .map_or_else(
                || self.token_range(start).end(),
                |index| self.token_range(index).end(),
            );
        TextRange::new(
            self.token_range(start).start(),
            end.max(self.token_range(start).start()),
        )
    }

    fn argument(&mut self, closer: SyntaxKind) {
        self.start(ARGUMENT);
        // R's grammar admits `NULL` as a tag (the `switch(x, NULL = , …)` idiom).
        let tagged = matches!(
            self.current(),
            Some(IDENT | STRING | RAW_STRING | DOTS | DOTDOTI | NULL_KW)
        ) && self
            .peek_significant(self.pos + 1, true)
            .is_some_and(|(kind, _)| kind == EQ);
        if tagged {
            match self.current() {
                Some(STRING | RAW_STRING | NULL_KW) => self.wrap(LITERAL),
                _ => self.wrap(NAME),
            }
            self.eat_trivia(true);
            debug_assert!(self.at(EQ));
            self.bump();
            self.eat_trivia(true);
            match self.current() {
                Some(COMMA) | None => {}
                Some(kind) if kind == closer => {}
                _ => {
                    if !self.value() {
                        self.error_expected("an argument value");
                        self.recover_argument(closer);
                    }
                }
            }
        } else if !self.value() {
            self.error_expected("an argument");
            self.recover_argument(closer);
        }
        self.finish();
    }

    /// Always makes progress: a mismatched closer at the recovery point belongs
    /// to nothing here and is consumed, so the list loop cannot spin.
    fn recover_argument(&mut self, closer: SyntaxKind) {
        let start = self.pos;
        self.start(ERROR);
        self.recover_in_list(closer);
        if self.pos == start
            && !matches!(self.current(), None | Some(COMMA))
            && self.current() != Some(closer)
        {
            self.bump();
            self.recover_in_list(closer);
        }
        self.finish();
    }

    fn recover_in_list(&mut self, closer: SyntaxKind) {
        let mut depth = 0u32;
        while let Some(kind) = self.current() {
            match kind {
                COMMA if depth == 0 => return,
                kind if kind == closer && depth == 0 => return,
                L_PAREN | L_BRACKET | L_BRACKET2 | L_BRACE => {
                    depth += 1;
                    self.bump();
                }
                R_PAREN | R_BRACKET | R_BRACE => {
                    if depth == 0 {
                        return;
                    }
                    depth -= 1;
                    self.bump();
                }
                _ => self.bump(),
            }
        }
    }

    /// `(` starts a tuple or record literal when it is empty or holds a comma at its own
    /// depth. R rejects both, so every parenthesized R expression keeps its meaning.
    fn literal_ahead(&self) -> bool {
        let kind_at = |pos: usize| self.kind_at(pos);
        if self
            .peek_significant(self.pos + 1, true)
            .is_some_and(|(kind, _)| kind == R_PAREN)
        {
            return true;
        }
        let mut depth = 0u32;
        let mut pos = self.pos + 1;
        while let Some(kind) = kind_at(pos) {
            match kind {
                ANNOTATION_MARKER => {
                    pos = self.annotation_region_end(pos);
                    continue;
                }
                COMMA if depth == 0 => return true,
                R_PAREN if depth == 0 => return false,
                L_PAREN | L_BRACKET | L_BRACE => depth += 1,
                L_BRACKET2 => depth += 2,
                R_PAREN | R_BRACKET | R_BRACE => match depth.checked_sub(1) {
                    Some(lower) => depth = lower,
                    None => return false,
                },
                _ => {}
            }
            pos += 1;
        }
        false
    }

    /// `match (value) {` with the `{` on the line of the closing `)`. R reads `match(value)` as a
    /// call to `base::match`, which a `{` on the same line cannot follow.
    fn match_ahead(&self) -> bool {
        let Some((L_PAREN, open)) = self.peek_significant(self.pos + 1, false) else {
            return false;
        };
        let kind_at = |pos: usize| self.kind_at(pos);
        let mut depth = 0u32;
        let mut pos = open;
        loop {
            let Some(kind) = kind_at(pos) else {
                return false;
            };
            match kind {
                ANNOTATION_MARKER => {
                    pos = self.annotation_region_end(pos);
                    continue;
                }
                L_PAREN | L_BRACKET | L_BRACE => depth += 1,
                L_BRACKET2 => depth += 2,
                R_PAREN | R_BRACKET | R_BRACE => {
                    depth = match depth.checked_sub(1) {
                        Some(lower) => lower,
                        None => return false,
                    };
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
            pos += 1;
        }
        matches!(self.peek_significant(pos + 1, false), Some((L_BRACE, _)))
    }

    /// `..name` alone as the first item of a record literal. `..name` is an ordinary R name, so
    /// `(..point, x = 3)` would otherwise be a record holding the variable `..point`; ry reads
    /// it as a copy of `point` with `x` replaced.
    fn spread_ahead(&self) -> bool {
        self.at(IDENT)
            && self
                .token_str(self.pos)
                .strip_prefix("..")
                .is_some_and(|name| name.starts_with(char::is_alphabetic))
            && self
                .peek_significant(self.pos + 1, true)
                .is_none_or(|(kind, _)| matches!(kind, COMMA | R_PAREN))
    }

    fn collection_literal(&mut self) {
        let checkpoint = self.checkpoint();
        let mut items = Vec::new();
        self.spread_allowed = true;
        self.argument_list_items(L_PAREN, Some(&mut items));
        let named = self.validate_items(&items, "literal");
        self.start_at(checkpoint, if named { RECORD_EXPR } else { TUPLE_EXPR });
        self.finish();
    }

    /// `[a, b]`: R reads `[` only after an operand, so in operand position it is free for ry's
    /// Array literal, and every R indexing expression keeps its meaning.
    fn array_literal(&mut self) {
        self.start(ARRAY_EXPR);
        let mut items = Vec::new();
        self.argument_list_items(L_BRACKET, Some(&mut items));
        for item in &items {
            match &item.kind {
                ItemKind::Empty => self.error_rule(item.range, "expected an item in this Array"),
                ItemKind::Dots => {
                    self.error_rule(item.range, "`...` cannot be spliced into an Array")
                }
                ItemKind::Named(_) => self.error_rule(
                    item.range,
                    "an Array item has no name; use a record such as `(x = 1, y = 2)` for named fields",
                ),
                ItemKind::Positional | ItemKind::Spread => {}
            }
        }
        self.finish();
    }

    /// R's lexer reads `[[` as one token, but in operand position it opens two nested Array
    /// literals, so the token is split in place.
    fn split_double_bracket(&mut self) {
        debug_assert!(self.at(L_BRACKET2));
        let single = TextSize::from(1);
        self.tokens[self.pos] = Token {
            kind: L_BRACKET,
            len: single,
        };
        self.tokens.insert(
            self.pos + 1,
            Token {
                kind: L_BRACKET,
                len: single,
            },
        );
        self.offsets
            .insert(self.pos + 1, self.offsets[self.pos] + 1);
        if self.examined.get() > self.pos {
            self.examined.set(self.examined.get() + 1);
        }
    }

    /// `@Name(value)`: prefix `@` is a syntax error in R, so the form is free. The
    /// value is whatever the parentheses hold, so `@Point(x = 1, y = 2)` wraps a record.
    fn new_expr(&mut self) {
        self.start(NEW_EXPR);
        self.start(NEW_TYPE);
        self.bump();
        self.inline_type(|parser, end| parser.ann_primary(end));
        self.finish();
        if self.at(L_PAREN) {
            if !self.primary() {
                self.error_expected("`(value)` after the nominal type");
            }
        } else {
            self.error_here("expected `(` right after the type in `@Name(value)`");
        }
        self.finish();
    }

    fn tag_expr(&mut self) {
        self.start(TAG_EXPR);
        self.bump();
        self.wrap(NAME);
        if self.at(L_PAREN) {
            let open = self.pos;
            let mut items = Vec::new();
            self.argument_list_items(L_PAREN, Some(&mut items));
            if items.is_empty() {
                let range = self.range_from(open);
                self.error_rule(
                    range,
                    "a tag without a payload is written without parentheses, as in `:None`",
                );
            }
            self.validate_items(&items, "tag payload");
        }
        self.finish();
    }

    /// Reports mixed, repeated, empty and spliced items, and returns whether the items are named
    /// fields rather than positional items.
    fn validate_items(&mut self, items: &[Item], what: &str) -> bool {
        let spread = items
            .first()
            .is_some_and(|item| item.kind == ItemKind::Spread);
        let named = spread
            || matches!(
                items.iter().find(|item| item.kind != ItemKind::Empty),
                Some(Item {
                    kind: ItemKind::Named(_),
                    ..
                })
            );
        let mut seen: Vec<&str> = Vec::new();
        for item in items {
            match &item.kind {
                ItemKind::Empty => {
                    self.error_rule(item.range, format!("expected an item in this {what}"));
                }
                ItemKind::Dots => {
                    self.error_rule(item.range, format!("`...` cannot be spliced into a {what}"));
                }
                ItemKind::Positional if named => self.error_rule(
                    item.range,
                    format!("this item needs a name: every field of a record is named, so a {what} cannot mix named and unnamed items"),
                ),
                ItemKind::Named(_) if !named => self.error_rule(
                    item.range,
                    format!("this item cannot have a name: no item of a tuple is named, so a {what} cannot mix named and unnamed items"),
                ),
                ItemKind::Named(name) => {
                    if seen.contains(&name.as_str()) {
                        self.error_rule(item.range, format!("the field `{name}` appears twice"));
                    } else {
                        seen.push(name);
                    }
                }
                ItemKind::Positional | ItemKind::Spread => {}
            }
        }
        named
    }

    fn match_expr(&mut self) {
        self.start(MATCH_EXPR);
        self.bump();
        self.eat_trivia(false);
        debug_assert!(self.at(L_PAREN));
        if self.literal_ahead() {
            self.collection_literal();
        } else {
            self.start(PAREN_EXPR);
            let open_range = self.token_range(self.pos);
            self.open_group();
            self.bump();
            self.eat_trivia(true);
            if !self.value() {
                self.error_expected("a value to match inside `match (…)`");
            }
            self.eat_trivia(true);
            self.end_group();
            if self.at(R_PAREN) {
                self.bump();
            } else {
                self.error_unclosed(open_range, "unclosed `(`; expected a matching `)`");
            }
            self.finish();
        }
        self.eat_trivia(false);
        if !self.at(L_BRACE) {
            // Only a malformed value stops short of the `{` the lookahead saw, and
            // that value already reported its error.
            self.finish();
            return;
        }
        let open_range = self.token_range(self.pos);
        self.groups.push(0);
        self.bump();
        loop {
            self.eat_trivia(true);
            match self.current() {
                None | Some(R_BRACE) => break,
                Some(SEMICOLON | COMMA) => {
                    self.bump();
                    continue;
                }
                _ => {}
            }
            self.match_arm();
            self.eat_trivia(false);
            match self.current() {
                None | Some(NEWLINE | SEMICOLON | COMMA | R_BRACE) => {}
                Some(_) => {
                    let found = self.describe_current();
                    self.error_here(format!(
                        "unexpected {found} after this arm; expected a newline, `;` or `,`"
                    ));
                    self.recover_until(|kind| {
                        matches!(kind, NEWLINE | SEMICOLON | COMMA | R_BRACE)
                    });
                }
            }
        }
        self.groups.pop();
        if self.at(R_BRACE) {
            self.bump();
        } else {
            self.error_unclosed(
                open_range,
                "unclosed `{` in this `match`; expected a matching `}`",
            );
        }
        self.finish();
    }

    fn match_arm(&mut self) {
        self.start(MATCH_ARM);
        if !self.pattern() {
            self.recover_until(|kind| {
                matches!(
                    kind,
                    NEWLINE | SEMICOLON | COMMA | R_BRACE | FAT_ARROW | IF_KW
                )
            });
        }
        self.eat_trivia(false);
        if self.at(IF_KW) {
            self.start(MATCH_GUARD);
            self.bump();
            self.eat_trivia(false);
            self.condition_parens("if");
            self.finish();
            self.eat_trivia(false);
        }
        if self.at(FAT_ARROW) {
            let arrow_range = self.token_range(self.pos);
            self.bump();
            self.eat_trivia(true);
            if !self.assignable(0) {
                self.error_at(arrow_range, "expected an expression after `=>`");
            }
        } else {
            self.error_expected("`=>` after this pattern");
            self.recover_until(|kind| matches!(kind, NEWLINE | SEMICOLON | COMMA | R_BRACE));
        }
        self.finish();
    }

    /// Returns false, consuming nothing, when no pattern starts here; the error is reported.
    fn pattern(&mut self) -> bool {
        if self.depth >= MAX_DEPTH {
            self.error_here("pattern nesting is too deep");
            return false;
        }
        self.depth += 1;
        let checkpoint = self.checkpoint();
        let mut produced = self.pattern_primary();
        if produced {
            let mut alternatives = 1usize;
            loop {
                let across_newlines = !self.newlines_significant();
                if !matches!(
                    self.peek_significant(self.pos, across_newlines),
                    Some((PIPE, _))
                ) {
                    break;
                }
                self.eat_trivia(false);
                if alternatives == 1 {
                    self.start_at(checkpoint, PATTERN_OR);
                }
                alternatives += 1;
                self.bump();
                self.eat_trivia(true);
                if !self.pattern_primary() {
                    produced = true;
                    break;
                }
            }
            if alternatives > 1 {
                self.finish();
            }
            // `as` binds looser than `|`, so `:A | :B as x` names whichever alternative matched.
            loop {
                let across_newlines = !self.newlines_significant();
                match self.peek_significant(self.pos, across_newlines) {
                    Some((IDENT, at)) if self.token_str(at) == "as" => {}
                    _ => break,
                }
                self.eat_trivia(false);
                self.start_at(checkpoint, PATTERN_AS);
                self.bump();
                self.eat_trivia(false);
                if self.at(IDENT) && !self.rest_ahead() {
                    self.wrap(NAME);
                } else {
                    self.error_expected("a name after `as`");
                }
                self.finish();
            }
        }
        self.depth -= 1;
        produced
    }

    /// `..` or `..name`: the rest of a list or record pattern, binding it to `name` when given.
    fn rest_ahead(&self) -> bool {
        self.at(IDENT)
            && self
                .token_str(self.pos)
                .strip_prefix("..")
                .is_some_and(|name| name.is_empty() || name.starts_with(char::is_alphabetic))
    }

    fn pattern_primary(&mut self) -> bool {
        let Some(kind) = self.current() else {
            self.error_expected("a pattern");
            return false;
        };
        match kind {
            UNDERSCORE => self.wrap(PATTERN_WILDCARD),
            IDENT if self.rest_ahead() => {
                self.error_here(
                    "`..` may only stand in a list pattern, end a record pattern, or stand for a tag's payload",
                );
                self.wrap(PATTERN_REST);
            }
            IDENT => {
                if matches!(self.token_str(self.pos), "T" | "F") {
                    let suggestion = if self.token_str(self.pos) == "T" {
                        "TRUE"
                    } else {
                        "FALSE"
                    };
                    self.error_here(format!(
                        "`{}` in a pattern would bind any value to a variable; write `{suggestion}` to match the logical value",
                        self.token_str(self.pos)
                    ));
                }
                self.start(PATTERN_BIND);
                self.wrap(NAME);
                self.finish();
            }
            INTEGER | DOUBLE | COMPLEX | SUFFIXED_NUMBER | STRING | RAW_STRING => {
                self.start(PATTERN_LITERAL);
                self.wrap(LITERAL);
                self.finish();
            }
            _ if (TRUE_KW..=NA_CHARACTER_KW).contains(&kind) => {
                self.start(PATTERN_LITERAL);
                self.wrap(LITERAL);
                self.finish();
            }
            MINUS
                if matches!(
                    self.kind_at(self.pos + 1),
                    Some(INTEGER | DOUBLE | COMPLEX | SUFFIXED_NUMBER | INF_KW)
                ) =>
            {
                self.start(PATTERN_LITERAL);
                self.bump();
                self.wrap(LITERAL);
                self.finish();
            }
            COLON if self.next_token_is(IDENT) => {
                self.start(PATTERN_TAG);
                self.bump();
                self.wrap(NAME);
                if self.at(L_PAREN) {
                    let checkpoint = self.checkpoint();
                    let shape = self.pattern_list(true);
                    if shape.items == 0 && !shape.rest {
                        self.error_rule(
                            shape.range,
                            "a tag without a payload is matched without parentheses, as in `:None`",
                        );
                    }
                    self.start_at(checkpoint, PATTERN_LIST);
                    self.finish();
                }
                self.finish();
            }
            L_BRACKET | L_BRACKET2 => self.array_pattern(),
            L_PAREN => {
                let checkpoint = self.checkpoint();
                let shape = self.pattern_list(false);
                let grouping =
                    shape.items == 1 && !shape.trailing_comma && !shape.named && !shape.rest;
                if shape.items == 1 && !shape.trailing_comma && shape.named && !shape.rest {
                    self.error_rule(
                        shape.range,
                        "a one-field record pattern needs a trailing comma, as in `(name = p,)`",
                    );
                }
                self.start_at(
                    checkpoint,
                    if grouping {
                        PATTERN_PAREN
                    } else {
                        PATTERN_LIST
                    },
                );
                self.finish();
            }
            _ => {
                self.error_expected("a pattern");
                return false;
            }
        }
        true
    }

    /// `[p1, .., last]`: a list of exactly these items, or of at least them with a `..`.
    fn array_pattern(&mut self) {
        if self.at(L_BRACKET2) {
            self.split_double_bracket();
        }
        self.start(PATTERN_ARRAY);
        let open_range = self.token_range(self.pos);
        self.open_group();
        self.bump();
        let mut rest = false;
        loop {
            self.eat_trivia(true);
            match self.current() {
                None | Some(R_BRACKET) => break,
                _ => {}
            }
            if self.rest_ahead() {
                if rest {
                    self.error_here("a list pattern takes at most one `..`");
                }
                rest = true;
                self.wrap(PATTERN_REST);
            } else if !self.pattern() {
                self.recover_in_list(R_BRACKET);
            }
            self.eat_trivia(true);
            match self.current() {
                Some(COMMA) => self.bump(),
                Some(R_BRACKET) | None => break,
                Some(_) => {
                    if !self.recover_list_separator(R_BRACKET, "`,` or `]` in this list pattern") {
                        break;
                    }
                }
            }
        }
        self.end_group();
        if self.at(R_BRACKET) {
            self.bump();
        } else {
            self.error_unclosed(
                open_range,
                "unclosed `[` in this pattern; expected a matching `]`",
            );
        }
        self.finish();
    }

    /// Recovers past unexpected tokens inside a comma-separated list; returns `false` when a
    /// stray closer belongs to an enclosing construct and the loop should stop.
    fn recover_list_separator(&mut self, closer: SyntaxKind, expected: &str) -> bool {
        self.error_expected(expected);
        let before = self.pos;
        self.recover_in_list(closer);
        match self.current() {
            Some(COMMA) => {
                self.bump();
                true
            }
            Some(kind) if kind == closer => true,
            _ if self.pos == before => false,
            _ => true,
        }
    }

    /// The parenthesized items of a tuple, record or payload pattern, without the wrapping node.
    fn pattern_list(&mut self, payload: bool) -> PatternListShape {
        let open = self.pos;
        let open_range = self.token_range(self.pos);
        self.open_group();
        self.bump();
        let mut shape = PatternListShape::default();
        let mut positional = 0usize;
        let mut names: Vec<String> = Vec::new();
        loop {
            self.eat_trivia(true);
            match self.current() {
                None | Some(R_PAREN) => break,
                _ => {}
            }
            let item_start = self.pos;
            if shape.rest {
                self.error_here("`..` must be the last item of a pattern");
            }
            if self.rest_ahead() {
                if self.token_str(self.pos) != ".." {
                    shape.named_rest = Some(self.token_range(self.pos));
                }
                self.wrap(PATTERN_REST);
                shape.rest = true;
            } else if self.at(IDENT)
                && self
                    .peek_significant(self.pos + 1, true)
                    .is_some_and(|(kind, _)| kind == EQ)
            {
                let name = self.token_str(self.pos).to_owned();
                if names.contains(&name) {
                    self.error_here(format!("the field `{name}` appears twice"));
                }
                names.push(name);
                self.start(PATTERN_FIELD);
                self.wrap(NAME);
                self.eat_trivia(true);
                self.bump();
                self.eat_trivia(true);
                // `(x =, y =)` puns: each field binds a name of its own spelling.
                if !matches!(self.current(), None | Some(COMMA | R_PAREN)) && !self.pattern() {
                    self.recover_in_list(R_PAREN);
                }
                self.finish();
                shape.named = true;
                shape.items += 1;
            } else {
                if !self.pattern() {
                    self.recover_in_list(R_PAREN);
                }
                positional += 1;
                shape.items += 1;
            }
            if shape.named && positional > 0 {
                let range = self.range_from(item_start);
                self.error_rule(range, "a pattern cannot mix named fields and unnamed items");
                positional = 0;
            }
            self.eat_trivia(true);
            shape.trailing_comma = false;
            match self.current() {
                Some(COMMA) => {
                    self.bump();
                    shape.trailing_comma = true;
                }
                Some(R_PAREN) | None => break,
                Some(_) => {
                    if !self.recover_list_separator(R_PAREN, "`,` or `)` in this pattern") {
                        break;
                    }
                }
            }
        }
        self.end_group();
        if self.at(R_PAREN) {
            self.bump();
        } else {
            self.error_unclosed(
                open_range,
                "unclosed `(` in this pattern; expected a matching `)`",
            );
        }
        shape.range = self.range_from(open);
        if shape.rest
            && !shape.named
            && (shape.named_rest.is_some() || !(payload && shape.items == 0))
        {
            self.error_rule(
                shape.range,
                "`..` ignores the remaining fields of a record pattern, so it needs named fields before it",
            );
        } else if let Some(range) = shape.named_rest {
            self.error_rule(
                range,
                "a record pattern's `..` ignores the remaining fields, so it takes no name; only a list pattern binds its rest. Write `..` and read other fields from the matched value",
            );
        }
        shape
    }

    fn open_group(&mut self) {
        if let Some(depth) = self.groups.last_mut() {
            *depth += 1;
        }
    }

    fn end_group(&mut self) {
        if let Some(depth) = self.groups.last_mut() {
            *depth = depth.saturating_sub(1);
        }
    }
}

const CALL_BP: u8 = 40;
const NAMESPACE_BP: u8 = 38;
const FIELD_BP: u8 = 36;
const POW_BP: u8 = 34;
const UNARY_SIGN_BP: u8 = 32;
const COLON_BP: u8 = 30;
const SPECIAL_BP: u8 = 28;
const MUL_BP: u8 = 26;
const ADD_BP: u8 = 24;
const COMPARE_BP: u8 = 22;
const UNARY_NOT_BP: u8 = 20;
const AND_BP: u8 = 18;
const OR_BP: u8 = 16;
const TILDE_BP: u8 = 14;
const RIGHT_ASSIGN_BP: u8 = 12;
const LEFT_ASSIGN_BP: u8 = 10;
// GNU R's grammar takes `=` outside `expr`, so it binds looser than `<-` whatever the order of
// its precedence declarations: `a = b <- c` is `a = (b <- c)`.
const EQ_ASSIGN_BP: u8 = 8;
const HELP_BP: u8 = 2;
// The body of a function, a branch or a loop ends before `?`: `function(x) x ? f` asks for help
// on the function.
const BODY_BP: u8 = HELP_BP + 1;

/// How tightly an infix operator binds its left and right operands: an operand stays with the
/// operator whose power on its side is higher. Editors use it to parenthesize only where an
/// inserted expression would otherwise regroup.
pub fn infix_binding_power(kind: SyntaxKind) -> Option<(u8, u8)> {
    let (left, right) = match kind {
        QUESTION => (HELP_BP, HELP_BP + 1),
        LESS_MINUS | LESS2_MINUS | COLON_EQ => (LEFT_ASSIGN_BP, LEFT_ASSIGN_BP),
        EQ => (EQ_ASSIGN_BP, EQ_ASSIGN_BP),
        MINUS_GREATER | MINUS_GREATER2 => (RIGHT_ASSIGN_BP, RIGHT_ASSIGN_BP + 1),
        TILDE => (TILDE_BP, TILDE_BP + 1),
        PIPE2 | PIPE => (OR_BP, OR_BP + 1),
        AMP2 | AMP => (AND_BP, AND_BP + 1),
        EQ2 | BANG_EQ | LESS | GREATER | LESS_EQ | GREATER_EQ => (COMPARE_BP, COMPARE_BP + 1),
        PLUS | MINUS => (ADD_BP, ADD_BP + 1),
        STAR | SLASH => (MUL_BP, MUL_BP + 1),
        SPECIAL | PIPE_GREATER => (SPECIAL_BP, SPECIAL_BP + 1),
        COLON => (COLON_BP, COLON_BP + 1),
        CARET => (POW_BP, POW_BP - 1),
        _ => return None,
    };
    Some((left, right))
}

/// Must stay in lockstep with the tokens `primary` accepts.
fn starts_expression(kind: SyntaxKind) -> bool {
    kind.is_keyword() && !matches!(kind, ELSE_KW | IN_KW)
        || matches!(
            kind,
            IDENT
                | DOTS
                | DOTDOTI
                | UNDERSCORE
                | INTEGER
                | DOUBLE
                | COMPLEX
                | SUFFIXED_NUMBER
                | STRING
                | RAW_STRING
                | FSTRING_START
                | MINUS
                | PLUS
                | BANG
                | TILDE
                | QUESTION
                | L_PAREN
                | L_BRACKET
                | L_BRACKET2
                | L_BRACE
                | BACKSLASH
        )
}

struct Item {
    kind: ItemKind,
    range: TextRange,
}

#[derive(PartialEq, Eq)]
enum ItemKind {
    Empty,
    Positional,
    Dots,
    Named(String),
    /// `..base` opening a record update.
    Spread,
}

#[derive(Default)]
struct PatternListShape {
    items: usize,
    named: bool,
    rest: bool,
    /// Where a rest written `..name` is: a record or payload rest binds nothing.
    named_rest: Option<TextRange>,
    trailing_comma: bool,
    range: TextRange,
}

/// A field name written as a string or in backticks names the same field as a bare name.
fn unquoted(text: &str) -> &str {
    if text.ends_with(['"', '\'']) && text.starts_with(['r', 'R']) {
        return raw_string_content(text);
    }
    let bytes = text.as_bytes();
    match (bytes.first(), bytes.last()) {
        (Some(b'"' | b'\'' | b'`'), Some(last)) if bytes.len() >= 2 && last == &bytes[0] => {
            &text[1..text.len() - 1]
        }
        _ => text,
    }
}
