macro_rules! define_syntax_kind {
    (
        tokens_before_keywords: { $( $(#[$tb_meta:meta])* $tb:ident => $tb_display:literal, )* }
        keywords: { $( $(#[$kw_meta:meta])* $kw:ident => $kw_text:literal, )* }
        tokens_after_keywords: { $( $(#[$ta_meta:meta])* $ta:ident => $ta_display:literal, )* }
        nodes: { $( $(#[$nd_meta:meta])* $nd:ident => $nd_display:literal, )* }
    ) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(u16)]
        #[allow(non_camel_case_types)]
        pub enum SyntaxKind {
            $( $(#[$tb_meta])* $tb, )*
            $( $(#[$kw_meta])* $kw, )*
            $( $(#[$ta_meta])* $ta, )*
            $( $(#[$nd_meta])* $nd, )*
        }

        /// R's reserved words, in the order the grammar declares them.
        pub const KEYWORDS: [(&str, SyntaxKind); { 0 $(+ { let _ = $kw_text; 1 })* }] = [
            $( ($kw_text, SyntaxKind::$kw), )*
        ];

        impl SyntaxKind {
            pub fn display(self) -> &'static str {
                match self {
                    $( SyntaxKind::$tb => $tb_display, )*
                    $( SyntaxKind::$kw => concat!("`", $kw_text, "`"), )*
                    $( SyntaxKind::$ta => $ta_display, )*
                    $( SyntaxKind::$nd => $nd_display, )*
                }
            }
        }
    };
}

define_syntax_kind! {
    tokens_before_keywords: {
        WHITESPACE => "whitespace",
        NEWLINE => "newline",
        COMMENT => "comment",
        /// The annotation body after `#:` is lexed into ordinary tokens.
        ANNOTATION_MARKER => "`#:`",

        INTEGER => "integer literal",
        DOUBLE => "number",
        COMPLEX => "complex literal",
        /// A number with a ry type suffix, as in `5i64`, `0xFFu8` or `1.5f32`.
        SUFFIXED_NUMBER => "suffixed number",
        STRING => "string",
        RAW_STRING => "raw string",
        /// `f"` or `f'`, which opens an f-string.
        FSTRING_START => "f-string",
        /// Literal text between an f-string's interpolations, `{{` and `}}` included.
        FSTRING_TEXT => "f-string text",
        /// The quote that closes an f-string.
        FSTRING_END => "end of the f-string",

        IDENT => "identifier",
        DOTS => "`...`",
        DOTDOTI => "`..N`",
        UNDERSCORE => "`_`",
    }
    keywords: {
        FUNCTION_KW => "function",
        IF_KW => "if",
        ELSE_KW => "else",
        REPEAT_KW => "repeat",
        WHILE_KW => "while",
        FOR_KW => "for",
        IN_KW => "in",
        NEXT_KW => "next",
        BREAK_KW => "break",
        TRUE_KW => "TRUE",
        FALSE_KW => "FALSE",
        NULL_KW => "NULL",
        INF_KW => "Inf",
        NAN_KW => "NaN",
        NA_KW => "NA",
        NA_INTEGER_KW => "NA_integer_",
        NA_REAL_KW => "NA_real_",
        NA_COMPLEX_KW => "NA_complex_",
        NA_CHARACTER_KW => "NA_character_",
    }
    tokens_after_keywords: {
        PLUS => "`+`",
        MINUS => "`-`",
        STAR => "`*`",
        SLASH => "`/`",
        CARET => "`^`",
        SPECIAL => "`%…%` operator",
        PIPE_GREATER => "`|>`",
        LESS => "`<`",
        GREATER => "`>`",
        LESS_EQ => "`<=`",
        GREATER_EQ => "`>=`",
        EQ2 => "`==`",
        BANG_EQ => "`!=`",
        BANG => "`!`",
        AMP => "`&`",
        AMP2 => "`&&`",
        PIPE => "`|`",
        PIPE2 => "`||`",
        TILDE => "`~`",
        QUESTION => "`?`",
        LESS_MINUS => "`<-`",
        LESS2_MINUS => "`<<-`",
        MINUS_GREATER => "`->`",
        MINUS_GREATER2 => "`->>`",
        EQ => "`=`",
        /// `=>`, which separates a `match` arm's pattern from its body. R has no such token.
        FAT_ARROW => "`=>`",
        COLON_EQ => "`:=`",
        COLON => "`:`",
        COLON2 => "`::`",
        COLON3 => "`:::`",
        DOLLAR => "`$`",
        AT => "`@`",

        L_PAREN => "`(`",
        R_PAREN => "`)`",
        L_BRACE => "`{`",
        R_BRACE => "`}`",
        L_BRACKET => "`[`",
        /// Closed by two separate `]` tokens, as in R's own grammar.
        L_BRACKET2 => "`[[`",
        R_BRACKET => "`]`",
        COMMA => "`,`",
        SEMICOLON => "`;`",
        BACKSLASH => "`\\`",

        ERROR_TOKEN => "unrecognized text",
    }
    nodes: {
        SOURCE_FILE => "source file",
        NAME => "name",
        LITERAL => "literal",
        BINARY_EXPR => "binary expression",
        UNARY_EXPR => "unary expression",
        PAREN_EXPR => "parenthesized expression",
        BRACE_EXPR => "braced expression",
        CALL_EXPR => "call",
        ARGUMENT_LIST => "argument list",
        ARGUMENT => "argument",
        SUBSET_EXPR => "subset expression",
        SUBSET2_EXPR => "subset expression",
        DOLLAR_EXPR => "`$` extraction",
        AT_EXPR => "`@` extraction",
        NAMESPACE_EXPR => "namespace access",
        FUNCTION_DEF => "function definition",
        PARAMETER_LIST => "parameter list",
        PARAMETER => "parameter",
        IF_EXPR => "`if` expression",
        FOR_EXPR => "`for` loop",
        WHILE_EXPR => "`while` loop",
        REPEAT_EXPR => "`repeat` loop",
        BREAK_EXPR => "`break`",
        NEXT_EXPR => "`next`",
        /// `(a, b)`, a ry tuple literal.
        TUPLE_EXPR => "tuple",
        /// `(x = 1, y = 2)`, a ry record literal.
        RECORD_EXPR => "record",
        /// `[a, b]`, a ry Array literal.
        ARRAY_EXPR => "Array",
        /// `:Name` or `:Name(payload)`, a ry tag constructor.
        TAG_EXPR => "tag",
        /// `match (value) { arms }`.
        MATCH_EXPR => "`match` expression",
        /// `f"text {expr} text"`: [`FSTRING_START`], text and [`FSTRING_INTERPOLATION`]s, then
        /// [`FSTRING_END`].
        FSTRING => "f-string",
        /// `{expr}` inside an [`FSTRING`].
        FSTRING_INTERPOLATION => "f-string interpolation",
        /// `try f(x)`, which returns an `:Err` from the enclosing function and unwraps an `:Ok`.
        TRY_EXPR => "`try` expression",
        /// `..base`, the first item of a record update `(..base, x = 3)`.
        RECORD_SPREAD => "record spread",
        /// `@Name(value)`, which introduces a nominal type: a [`NEW_TYPE`] then a [`PAREN_EXPR`].
        NEW_EXPR => "nominal constructor",
        MATCH_ARM => "`match` arm",
        /// `if (condition)` between an arm's pattern and its `=>`.
        MATCH_GUARD => "arm guard",
        PATTERN_WILDCARD => "`_` pattern",
        PATTERN_BIND => "binding pattern",
        PATTERN_LITERAL => "literal pattern",
        PATTERN_TAG => "tag pattern",
        /// The parenthesized items of a tuple or record pattern, or of a tag's payload.
        PATTERN_LIST => "pattern list",
        /// `name = pattern` inside a [`PATTERN_LIST`].
        PATTERN_FIELD => "field pattern",
        /// `..`, which lets a record pattern ignore the remaining fields.
        PATTERN_REST => "`..` pattern",
        PATTERN_OR => "alternative patterns",
        PATTERN_PAREN => "parenthesized pattern",
        /// `[p1, ..rest, last]`, a list pattern.
        PATTERN_ARRAY => "list pattern",
        /// `pattern as name`, which also binds the whole value to `name`.
        PATTERN_AS => "`as` pattern",

        /// Consecutive `#:` lines stitched into one node.
        ANNOTATION => "type annotation",
        ANNOTATION_DIRECTIVE => "annotation directive",
        TYPE_REF => "type",
        TYPE_APPLY => "generic type",
        TYPE_VECTOR => "vector type",
        TYPE_UNION => "union type",
        TYPE_FUNCTION => "function type",
        TYPE_PARAMETER_LIST => "type parameter list",
        TYPE_PARAMETER => "type parameter",
        TYPE_BINDER_LIST => "type binder list",
        TYPE_BINDER => "type binder",
        TYPE_RECORD => "record type",
        TYPE_FIELD => "record field",
        TYPE_TUPLE => "tuple type",
        TYPE_LIST => "list type",
        TYPE_PAREN => "parenthesized type",
        TYPE_ARG_LIST => "type argument list",
        /// An inline `: TYPE` after a binding's name or a parameter's name.
        TYPE_ASCRIPTION => "type annotation",
        /// An inline `-> TYPE` between a function's parameter list and its body.
        RETURN_TYPE => "return type annotation",
        /// `:Name` or `:Name(payload)` in a type.
        TYPE_TAG => "tag type",
        /// The parenthesized payload of a [`TYPE_TAG`].
        TYPE_TAG_PAYLOAD => "tag payload type",
        /// `..`, the last member of an open tag union.
        TYPE_OTHER_TAGS => "`..`",
        /// `..R`, the row variable that ends an open `DataFrame{...}` or `Record{...}` type.
        TYPE_ROW => "row variable",
        /// `type Name<T> = TYPE` or `alias Name = TYPE`, an inline type definition statement.
        TYPE_DEFINITION => "type definition",
        /// The `@Name` or `@Name<Args>` head of a [`NEW_EXPR`].
        NEW_TYPE => "nominal type",
        /// `@pure` before a function's keyword, declaring that calling it has no effect.
        PURE_MARKER => "purity marker",

        ERROR => "error",
    }
}

use SyntaxKind::*;

impl SyntaxKind {
    /// Kinds are laid out tokens first, then nodes, so one comparison tells them apart.
    pub fn is_node(self) -> bool {
        self as u16 >= SyntaxKind::SOURCE_FILE as u16
    }

    pub fn is_trivia(self) -> bool {
        matches!(self, WHITESPACE | NEWLINE | COMMENT)
    }

    /// A node R's reading of the program does not hold: a `#:` comment, an inline annotation
    /// or a type declaration. R sees the text with these erased.
    pub fn is_erased(self) -> bool {
        matches!(
            self,
            ANNOTATION
                | TYPE_ASCRIPTION
                | RETURN_TYPE
                | TYPE_BINDER_LIST
                | TYPE_DEFINITION
                | NEW_TYPE
                | PURE_MARKER
        )
    }

    pub fn is_keyword(self) -> bool {
        (FUNCTION_KW..=NA_CHARACTER_KW).contains(&self)
    }

    /// A backticked spelling is never a keyword.
    pub fn from_keyword(word: &str) -> Option<SyntaxKind> {
        // A keyword is 2 to 13 bytes and starts with one of a few letters, so most names
        // are rejected before any comparison.
        if !(2..=13).contains(&word.len())
            || !matches!(
                word.as_bytes()[0],
                b'f' | b'i' | b'e' | b'r' | b'w' | b'n' | b'b' | b'T' | b'F' | b'N' | b'I'
            )
        {
            return None;
        }
        KEYWORDS
            .iter()
            .find(|(spelling, _)| *spelling == word)
            .map(|(_, kind)| *kind)
    }
}
