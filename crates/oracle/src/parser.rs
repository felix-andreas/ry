//! The parser fuzz program: source fragments handed to `parse(text =)`, with the tree each
//! parses to, or the error it is rejected with, printed in full.
//!
//! A program is a prelude and one `p_("<fragment>")` statement per fragment, so the reducer
//! shrinks a finding to one line. `p_` prints a structural dump of each expression: a call as
//! `(head argument ...)` with argument names, a symbol by name, a string by its bytes and encoding
//! mark, a number by its type and bits. Deparsed text would hide what a parser gets wrong (an
//! integer read as a double, the grouping of `-a^b`, an escape decoded to another byte).
//!
//! A seed enables a random subset of [`FragmentFamily`]s. Most write text that should parse, and
//! two damage it by one token or draw tokens blindly, so both the tree and the refusal are tested.
//!
//! A fragment with an inline annotation is not generated, and one where ry's parser finds a
//! record, a tuple or another ry construct is passed in the mode `"extension"`, where `p_` prints
//! only that R rejects it. Text GNU R accepts and ry reads as its own syntax still differs.
//!
//! A rejected fragment prints its whole error message only in the mode `"message"`, which the
//! string and number families use, because there the lexer refuses; GNU R prints an
//! uninitialized line number after "invalid \u{xxxx} sequence", so that message loses its
//! location. Other families print only that the fragment was rejected, and no warnings.

use syntax::{
    SyntaxKind::{
        ARRAY_EXPR, FSTRING, MATCH_EXPR, NEW_EXPR, PURE_MARKER, RECORD_EXPR, SUFFIXED_NUMBER,
        TAG_EXPR, TRY_EXPR, TUPLE_EXPR, TYPE_DEFINITION,
    },
    erase_inline_annotations, parse,
    testing::{FRAGMENT_FAMILIES, FragmentFamily, SplitMix64, source_fragment},
};

const FRAGMENTS_PER_PROGRAM: usize = 60;

/// The parser fuzz program for `seed`.
pub fn program(seed: u64) -> String {
    let mut rng = SplitMix64(seed ^ 0x7061_7273_6572_5f66);
    // One seed in eight uses every family, so that the whole space is also sampled densely.
    let mut families: Vec<FragmentFamily> = if rng.chance(1, 8) {
        FRAGMENT_FAMILIES.to_vec()
    } else {
        FRAGMENT_FAMILIES
            .into_iter()
            .filter(|_| rng.chance(1, 2))
            .collect()
    };
    if families.is_empty() {
        families.push(FRAGMENT_FAMILIES[rng.below(FRAGMENT_FAMILIES.len())]);
    }
    let mut out = format!("# parser fuzz program, seed {seed}, families {families:?}\n{PRELUDE}");
    let mut written = 0;
    // A fragment ry reads as annotated code has no R program to compare, so the draw repeats;
    // the bound keeps a seed whose families write mostly such text from looping.
    for _ in 0..FRAGMENTS_PER_PROGRAM * 4 {
        if written == FRAGMENTS_PER_PROGRAM {
            break;
        }
        let family = families[rng.below(families.len())];
        let text = source_fragment(&mut rng, family);
        let Some(extension) = ry_extension(&text) else {
            continue;
        };
        let mode = match family {
            _ if extension => ", \"extension\"",
            FragmentFamily::Text | FragmentFamily::Number => "",
            _ => ", \"answer\"",
        };
        out.push_str(&format!("p_(\"{}\"{mode})\n", r_string_body(&text)));
        written += 1;
    }
    out
}

/// Whether ry's parser reads `text` as ry's own syntax, which GNU R rejects by design, or `None`
/// for text that has no R program to compare: an inline annotation erases to another program, a
/// carriage return is a line break only to ry, and a `#:` comment is ry's to parse.
fn ry_extension(text: &str) -> Option<bool> {
    if text.contains('\r') || text.contains("#:") {
        return None;
    }
    let parsed = parse(text);
    let mut extension = false;
    for element in parsed.syntax_node().descendants_with_tokens() {
        match element.kind() {
            TYPE_DEFINITION | NEW_EXPR | PURE_MARKER => return None,
            TUPLE_EXPR | RECORD_EXPR | ARRAY_EXPR | TAG_EXPR | MATCH_EXPR | FSTRING | TRY_EXPR
            | SUFFIXED_NUMBER => extension = true,
            _ => {}
        }
    }
    (erase_inline_annotations(&parsed) == text).then_some(extension)
}

/// `text` as the body of a double-quoted R string literal.
fn r_string_body(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            control if (control as u32) < 0x20 || control == '\u{7f}' => {
                out.push_str(&format!("\\x{:02x}", control as u32));
            }
            other => out.push(other),
        }
    }
    out
}

/// `dump_` prints a parsed expression's structure. `p_` parses one fragment and prints the
/// dump of every expression, or the error, then each warning the parse raised.
const PRELUDE: &str = r#"hex_ <- function(s) paste(as.character(charToRaw(s)), collapse = "")
name_ <- function(n) {
    if (grepl("^[A-Za-z.][A-Za-z0-9._]*$", n)) n else paste0("`", hex_(n), ":", Encoding(n), "`")
}
bits_ <- function(x) paste(as.character(writeBin(x, raw(), endian = "big")), collapse = "")
parts_ <- function(e) {
    n <- names(e)
    parts <- character(length(e))
    for (i in seq_along(e)) {
        part <- if (identical(e[[i]], quote(expr = ))) "<empty>" else dump_(e[[i]])
        parts[i] <- if (!is.null(n) && !is.na(n[i]) && nzchar(n[i])) paste0(name_(n[i]), "=", part) else part
    }
    paste(parts, collapse = " ")
}
dump_ <- function(e) {
    switch(typeof(e),
        symbol = name_(as.character(e)),
        language = paste0("(", parts_(e), ")"),
        pairlist = paste0("[", parts_(e), "]"),
        double = paste0("dbl:", bits_(e)),
        integer = paste0("int:", e),
        logical = paste0("lgl:", e),
        complex = paste0("cplx:", bits_(Re(e)), "+", bits_(Im(e))),
        character = if (is.na(e)) "str:NA" else paste0("str:", hex_(e), ":", Encoding(e)),
        "NULL" = "NULL",
        paste0("<", typeof(e), ">"))
}
n_ <- 0L
p_ <- function(s, mode = "message") {
    warnings <- character()
    result <- withCallingHandlers(
        tryCatch({
            es <- parse(text = s, keep.source = FALSE)
            paste0("ok ", length(es), " ", paste(vapply(as.list(es), dump_, ""), collapse = " ; "))
        }, error = function(e) paste0("error ", sub("^(invalid \\\\[uUx][{]x+[}] sequence) [(].*[)]$", "\\1", conditionMessage(e)))),
        warning = function(w) {
            warnings <<- c(warnings, conditionMessage(w))
            invokeRestart("muffleWarning")
        })
    rejected <- startsWith(result, "error ")
    ry <- function() tryCatch({ parse(text = "f\"s\""); TRUE }, error = function(e) FALSE)
    if (mode == "extension" && (rejected || ry())) {
        result <- "R rejects"
        warnings <- character()
    } else if (mode != "message" && rejected) {
        result <- "error"
    }
    if (rejected) warnings <- character()
    n_ <<- n_ + 1L
    cat(n_, " ", result, "\n", sep = "")
    for (w in warnings) cat("  warning: ", w, "\n", sep = "")
}
"#;

#[cfg(test)]
mod tests {
    use {super::*, std::collections::HashSet};

    /// The outer program is plain R whatever the fragments hold, a seed gives one program, and
    /// seeds differ.
    #[test]
    fn programs_parse_and_are_deterministic() {
        let mut distinct = HashSet::new();
        for seed in 0..200 {
            let text = program(seed);
            let errors = parse(&text).errors().to_vec();
            assert!(
                errors.is_empty(),
                "seed {seed} gave a program that does not parse: {errors:?}\n{text}"
            );
            assert_eq!(text, program(seed), "seed {seed}");
            assert!(text.lines().filter(|line| line.starts_with("p_(")).count() >= 30);
            distinct.insert(text);
        }
        assert_eq!(distinct.len(), 200);
    }

    /// Every family writes both text ry's parser accepts and text it rejects, except a chain,
    /// which is well formed, and soup, which almost never is.
    #[test]
    fn families_reach_both_answers() {
        for family in FRAGMENT_FAMILIES {
            let mut rng = SplitMix64(7);
            let (mut accepted, mut rejected) = (0, 0);
            for _ in 0..400 {
                if parse(&source_fragment(&mut rng, family))
                    .errors()
                    .is_empty()
                {
                    accepted += 1;
                } else {
                    rejected += 1;
                }
            }
            if family != FragmentFamily::Soup {
                assert!(accepted > 20, "{family:?} parses {accepted} of 400");
            }
            if family != FragmentFamily::Chain {
                assert!(rejected > 4, "{family:?} is rejected {rejected} of 400");
            }
        }
    }
}
