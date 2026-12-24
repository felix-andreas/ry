# Runs one R file the way `Rscript` does (every top-level expression is evaluated in the
# global environment and visible values are printed) and writes what the script's own
# output cannot show to a JSON report: messages, warnings, the error that stopped the
# run, and the last value. Any engine that accepts `<script> <report>` and writes the same
# report can stand in for GNU R.
#
# Known differences from Rscript, which the cases avoid: the file is parsed as a whole, so a
# syntax error hides the output of the lines before it; the driver's own frames show up in
# sys.nframe() and sys.calls(); commandArgs(TRUE) holds the two paths; and quit() ends the
# run without a report.
#
# With ORACLE_PASSES above 1 the driver evaluates the same parsed expressions that many times in
# the one process. The report describes the first pass alone and is written after the last, so a
# crash in a later pass leaves no report. A later pass starts from the state the passes before it
# left, so what it prints is not compared: it follows a marker line on standard output, which
# the oracle cuts at.
#
# With `ORACLE_OBSERVE` set, the report also holds, in order, the deep observer's dump of every
# top-level value with its visibility and every condition's classes, message and call (observe.R,
# which the harness splices in below, so the script cannot see or replace it).
#
# The driver's frame encloses in the base environment, not the global one, so a script that
# rebinds `+` or `length` at top level leaves the driver's own calls alone. A visible value is
# printed the way R's top level prints it: base's `print` called on `x` in a frame that encloses
# in the global environment, so a print method the script defines is found. A case that shows a
# call of the driver's frames prints only its head (`sys.calls()[[1]][1]`), so its outcome does not
# depend on the text of this file.
local({
  # <observe.R>
  observing <- nzchar(Sys.getenv("ORACLE_OBSERVE"))
  observed <- list()
  observe_value <- function(result) {
    dump <- tryCatch(.oracle_observe(result$value), error = function(condition) {
      paste("the observer failed:", conditionMessage(condition))
    })
    observe_note(paste0(if (result$visible) "visible " else "invisible ", dump))
  }
  # Each entry starts with the number of the top-level expression it belongs to, so a
  # difference names the expression.
  position <- 0L
  observe_note <- function(text) observed[[length(observed) + 1L]] <<- paste0("[", position, "] ", text)
  observe_condition <- function(kind, condition) {
    observe_note(paste0(.oracle_observe_condition(kind, condition), " ", describe(condition)))
  }

  argv <- commandArgs(trailingOnly = TRUE)
  script <- argv[1L]
  report <- argv[2L]

  messages <- list()
  warnings <- list()
  errors <- list()
  last <- NULL

  # The evaluation frame below is an artifact of this driver: a condition signalled at top
  # level has no call under Rscript.
  top_level <- quote(eval(expression, globalenv()))

  describe <- function(condition) {
    call <- conditionCall(condition)
    if (identical(call, top_level)) call <- NULL
    text <- conditionMessage(condition)
    if (is.null(call)) text else paste0(text, " (in ", deparse(call, nlines = 1L), ")")
  }

  json_string <- function(text) {
    text <- gsub("\\", "\\\\", text, fixed = TRUE)
    text <- gsub("\"", "\\\"", text, fixed = TRUE)
    text <- gsub("\n", "\\n", text, fixed = TRUE)
    text <- gsub("\r", "\\r", text, fixed = TRUE)
    text <- gsub("\t", "\\t", text, fixed = TRUE)
    for (code in setdiff(1:31, c(9L, 10L, 13L))) {
      text <- gsub(rawToChar(as.raw(code)), sprintf("\\u%04x", code), text, fixed = TRUE, useBytes = TRUE)
    }
    paste0("\"", text, "\"")
  }
  # A loop can signal one warning tens of thousands of times, so each distinct text is escaped once.
  json_array <- function(items) {
    items <- as.character(unlist(items))
    distinct <- unique(items)
    escaped <- vapply(distinct, json_string, "")
    paste0("[", paste(escaped[match(items, distinct)], collapse = ","), "]")
  }

  report_text <- function() {
    value <- "null"
    if (!is.null(last)) {
      deparsed <- paste(
        deparse(last$value, control = c("keepNA", "keepInteger", "niceNames", "showAttributes")),
        collapse = "\n"
      )
      value <- sprintf("{\"kind\":%s,\"deparsed\":%s}", json_string(typeof(last$value)), json_string(deparsed))
    }
    sprintf(
      "{\"messages\":%s,\"warnings\":%s,\"errors\":%s,\"value\":%s,\"libraries\":%s,\"observed\":%s}\n",
      json_array(messages), json_array(warnings), json_array(errors), value,
      json_string(Sys.getenv("R_LIBS")), json_array(observed)
    )
  }

  expressions <- tryCatch(
    parse(script, keep.source = FALSE, encoding = "UTF-8"),
    error = function(condition) {
      errors[[1L]] <<- paste0("parse error: ", conditionMessage(condition))
      NULL
    }
  )

  for (expression in expressions) {
    position <- position + 1L
    failed <- FALSE
    withCallingHandlers(
      tryCatch(
        {
          result <- withVisible(eval(expression, globalenv()))
          last <- list(value = result$value)
          if (observing) observe_value(result)
          if (result$visible) {
            frame <- new.env(parent = globalenv())
            frame$x <- result$value
            eval(as.call(list(print, quote(x))), frame)
          }
        },
        error = function(condition) {
          if (observing) observe_condition("error", condition)
          errors[[length(errors) + 1L]] <<- describe(condition)
          last <<- NULL
          failed <<- TRUE
        }
      ),
      warning = function(condition) {
        if (observing) observe_condition("warning", condition)
        warnings[[length(warnings) + 1L]] <<- describe(condition)
        if (isTRUE(getOption("warn") >= 2)) return(invisible())
        invokeRestart("muffleWarning")
      },
      message = function(condition) {
        if (observing) observe_condition("message", condition)
        messages[[length(messages) + 1L]] <<- sub("\n$", "", conditionMessage(condition))
        invokeRestart("muffleMessage")
      }
    )
    if (failed) break
  }
  # The text is made before a later pass can change what the last value refers to.
  body <- report_text()

  passes <- suppressWarnings(as.integer(Sys.getenv("ORACLE_PASSES", "1")))
  if (!is.na(passes) && passes > 1L) {
    for (pass in 2:passes) {
      cat("\001oracle: pass ", pass, "\001\n", sep = "")
      for (expression in expressions) {
        failed <- FALSE
        withCallingHandlers(
          tryCatch(
            {
              result <- withVisible(eval(expression, globalenv()))
              if (result$visible) {
                frame <- new.env(parent = globalenv())
                frame$x <- result$value
                eval(as.call(list(print, quote(x))), frame)
              }
            },
            error = function(condition) failed <<- TRUE
          ),
          warning = function(condition) {
            if (isTRUE(getOption("warn") >= 2)) return(invisible())
            invokeRestart("muffleWarning")
          },
          message = function(condition) invokeRestart("muffleMessage")
        )
        if (failed) break
      }
    }
  }
  writeLines(body, report, useBytes = TRUE)
}, envir = new.env(parent = baseenv()))
