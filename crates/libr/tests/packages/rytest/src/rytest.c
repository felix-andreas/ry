#include <R.h>
#include <Rinternals.h>
#include <R_ext/Altrep.h>
#include <R_ext/GraphicsEngine.h>
#include <R_ext/Rdynload.h>
#include <R_ext/RS.h>
#include <stdio.h>
#include <stdint.h>
#include <string.h>

/* GNU R stops installing R_ext/PrtUtil.h in 4.6 but still exports its functions, so a package
   built against those headers declares the ones it calls. */
#if __has_include(<R_ext/PrtUtil.h>)
#include <R_ext/PrtUtil.h>
#else
void Rf_formatReal(const double *x, R_xlen_t n, int *w, int *d, int *e, int nsmall);
const char *Rf_EncodeReal0(double x, int w, int d, int e, const char *dec);
const char *Rf_EncodeInteger(int x, int w);
const char *Rf_EncodeLogical(int x, int w);
#define formatReal Rf_formatReal
#define EncodeReal0 Rf_EncodeReal0
#define EncodeInteger Rf_EncodeInteger
#define EncodeLogical Rf_EncodeLogical
#endif

/* Non-API entry points that GNU R 4.6 exports, or hides, without declaring them. Packages
   written for older R call them and declare them themselves, and their binaries must run in ry;
   the parentheses keep a function-like macro of the same name out of the declaration. */
SEXP (ATTRIB)(SEXP x);
SEXP (CLOENV)(SEXP x);
SEXP (ENCLOS)(SEXP x);
SEXP (FRAME)(SEXP x);
int (OBJECT)(SEXP x);
void *(DATAPTR)(SEXP x);
SEXP *(STRING_PTR)(SEXP x);
SEXP Rf_findVar(SEXP symbol, SEXP rho);
SEXP Rf_findVarInFrame(SEXP rho, SEXP symbol);
SEXP (PRENV)(SEXP x);
int (LEVELS)(SEXP x);

/* Values and vectors. */

SEXP rytest_sum(SEXP x)
{
    double total = 0;
    R_xlen_t n = XLENGTH(x);
    if (TYPEOF(x) == REALSXP) {
        const double *values = REAL_RO(x);
        for (R_xlen_t i = 0; i < n; i++)
            total += values[i];
    } else if (TYPEOF(x) == INTSXP) {
        const int *values = INTEGER_RO(x);
        for (R_xlen_t i = 0; i < n; i++) {
            if (values[i] == NA_INTEGER)
                return ScalarReal(NA_REAL);
            total += values[i];
        }
    } else {
        error("rytest_sum needs a numeric vector, not a %s", type2char(TYPEOF(x)));
    }
    return ScalarReal(total);
}

/* A named list of n strings, "item_1" to "item_n". */
SEXP rytest_make_list(SEXP count)
{
    int n = asInteger(count);
    SEXP list = PROTECT(allocVector(VECSXP, n));
    SEXP names = PROTECT(allocVector(STRSXP, n));
    char buffer[64];
    for (int i = 0; i < n; i++) {
        snprintf(buffer, sizeof buffer, "item_%d", i + 1);
        SET_VECTOR_ELT(list, i, mkString(buffer));
        snprintf(buffer, sizeof buffer, "n%d", i + 1);
        SET_STRING_ELT(names, i, mkChar(buffer));
    }
    setAttrib(list, R_NamesSymbol, names);
    UNPROTECT(2);
    return list;
}

/* Builds a long pairlist and a vector of vectors under allocation pressure, collecting in
   between, then checks every value survived. Returns the checksum. */
SEXP rytest_gc_churn(SEXP count)
{
    int n = asInteger(count);
    SEXP keep = PROTECT(allocVector(VECSXP, n));
    SEXP chain = R_NilValue;
    PROTECT_INDEX chain_index;
    PROTECT_WITH_INDEX(chain, &chain_index);
    for (int i = 0; i < n; i++) {
        SEXP element = allocVector(INTSXP, 3);
        INTEGER(element)[0] = i;
        INTEGER(element)[1] = i * 2;
        INTEGER(element)[2] = i * 3;
        SET_VECTOR_ELT(keep, i, element);
        allocVector(REALSXP, 100); /* garbage */
        chain = cons(ScalarInteger(i), chain);
        REPROTECT(chain, chain_index);
        if (i % 50 == 0)
            R_gc();
    }
    double checksum = 0;
    for (int i = 0; i < n; i++) {
        SEXP element = VECTOR_ELT(keep, i);
        if (INTEGER(element)[0] != i || INTEGER(element)[1] != 2 * i || INTEGER(element)[2] != 3 * i)
            error("element %d was corrupted", i);
        checksum += INTEGER(element)[2];
    }
    int expected = n - 1;
    for (SEXP cell = chain; cell != R_NilValue; cell = CDR(cell), expected--) {
        if (asInteger(CAR(cell)) != expected)
            error("pairlist cell %d was corrupted", expected);
    }
    UNPROTECT(2);
    return ScalarReal(checksum);
}

/* Keeps temporaries in C locals without PROTECT. GNU R may collect them; ry's handle scope
   keeps a native call's recent handouts alive. */
SEXP rytest_unprotected_temporaries(SEXP count)
{
    int n = asInteger(count);
    SEXP first = allocVector(INTSXP, 1);
    INTEGER(first)[0] = 41;
    SEXP second = mkString("kept");
    for (int i = 0; i < n; i++)
        allocVector(REALSXP, 64);
    R_gc();
    SEXP result = allocVector(VECSXP, 2);
    SET_VECTOR_ELT(result, 0, ScalarInteger(INTEGER(first)[0] + 1));
    SET_VECTOR_ELT(result, 1, second);
    return result;
}

/* PROTECT discipline. */

SEXP rytest_protect_leak(void)
{
    PROTECT(allocVector(INTSXP, 1));
    PROTECT(allocVector(INTSXP, 1));
    return ScalarLogical(TRUE);
}

SEXP rytest_unprotect_too_many(void)
{
    PROTECT(ScalarInteger(1));
    UNPROTECT(2);
    return R_NilValue;
}

SEXP rytest_protect_overflow(void)
{
    for (;;)
        PROTECT(R_NilValue);
    return R_NilValue;
}

SEXP rytest_protect_depth_error(void)
{
    PROTECT(ScalarInteger(1));
    PROTECT(ScalarInteger(2));
    PROTECT(ScalarInteger(3));
    error("failing with three objects protected");
    return R_NilValue;
}

/* Errors and non-local exits. */

SEXP rytest_error(SEXP message)
{
    error("custom: %s", CHAR(STRING_ELT(message, 0)));
    return R_NilValue;
}

SEXP rytest_errorcall(void)
{
    SEXP call = PROTECT(lang2(install("f"), ScalarInteger(1)));
    errorcall(call, "boom");
    return R_NilValue;
}

SEXP rytest_warning(void)
{
    warning("careful: %d", 42);
    return ScalarInteger(1);
}

SEXP rytest_eval(SEXP call, SEXP env)
{
    return eval(call, env);
}

SEXP rytest_try_eval(SEXP call)
{
    int failed = 0;
    SEXP value = R_tryEvalSilent(call, R_GlobalEnv, &failed);
    if (failed)
        return mkString(R_curErrorBuf());
    return value;
}

/* A call built the way sys and others build callbacks, with LANGSXP argument cells. */
SEXP rytest_lcons_call(SEXP fun, SEXP arg)
{
    SEXP call = PROTECT(LCONS(fun, LCONS(arg, R_NilValue)));
    int failed = 0;
    SEXP value = R_tryEval(call, R_GlobalEnv, &failed);
    UNPROTECT(1);
    if (failed)
        return mkString(R_curErrorBuf());
    return value;
}

static int cleanup_count = 0;
static int cleanup_jumped = -1;

static SEXP eval_body(void *data)
{
    return eval((SEXP) data, R_GlobalEnv);
}

static void count_cleanup(void *data, Rboolean jump)
{
    cleanup_count++;
    cleanup_jumped = jump;
}

SEXP rytest_unwind_protect(SEXP call)
{
    SEXP cont = PROTECT(R_MakeUnwindCont());
    SEXP result = R_UnwindProtect(eval_body, call, count_cleanup, NULL, cont);
    UNPROTECT(1);
    return result;
}

SEXP rytest_cleanup_state(void)
{
    SEXP state = allocVector(INTSXP, 2);
    INTEGER(state)[0] = cleanup_count;
    INTEGER(state)[1] = cleanup_jumped;
    return state;
}

static void toplevel_body(void *data)
{
    eval((SEXP) data, R_GlobalEnv);
}

SEXP rytest_toplevel(SEXP call)
{
    return ScalarLogical(R_ToplevelExec(toplevel_body, call));
}

static SEXP catch_handler(SEXP condition, void *data)
{
    SEXP message = VECTOR_ELT(condition, 0);
    char buffer[512];
    snprintf(buffer, sizeof buffer, "caught: %s", CHAR(STRING_ELT(message, 0)));
    return mkString(buffer);
}

SEXP rytest_try_catch(SEXP call)
{
    return R_tryCatchError(eval_body, call, catch_handler, NULL);
}

static SEXP call_r_handler(SEXP condition, void *data)
{
    SEXP call = PROTECT(lang2((SEXP) data, condition));
    eval(call, R_GlobalEnv);
    UNPROTECT(1);
    return R_NilValue;
}

/* Evaluates `expr` with `handler`, an R function, as its calling error handler. */
SEXP rytest_calling_error_handler(SEXP expr, SEXP handler)
{
    return R_withCallingErrorHandler(eval_body, expr, call_r_handler, handler);
}

static void plain_cleanup(void *data)
{
    cleanup_count++;
}

SEXP rytest_exec_with_cleanup(SEXP call)
{
    return R_ExecWithCleanup(eval_body, call, plain_cleanup, NULL);
}

static SEXP failing_handler(SEXP condition, void *data)
{
    error("from the handler");
    return R_NilValue;
}

static void count_finally(void *data)
{
    cleanup_count++;
}

SEXP rytest_try_catch_failing_handler(SEXP call)
{
    SEXP conds = PROTECT(mkString("error"));
    SEXP result = R_tryCatch(eval_body, call, conds, failing_handler, NULL, count_finally, NULL);
    UNPROTECT(1);
    return result;
}

/* Edge cases GNU R accepts. */

SEXP rytest_escaped_temporary(void)
{
    SEXP list = allocVector(VECSXP, 3);
    DATAPTR(list);
    SEXP strings = allocVector(STRSXP, 3);
    STRING_PTR(strings);
    return ScalarLogical(TRUE);
}

SEXP rytest_return_null(void)
{
    return NULL;
}

SEXP rytest_setcdr_any(void)
{
    SEXP cell = PROTECT(cons(ScalarInteger(1), R_NilValue));
    SETCDR(cell, ScalarInteger(2));
    SEXP tail = CDR(cell);
    UNPROTECT(1);
    return tail;
}

/* Removing dim through setAttrib drops dimnames too (tibble's matrixToDataFrame relies on it):
   returns the number of attributes left on a 2 x 2 matrix with dimnames. */
SEXP rytest_remove_dim(void)
{
    SEXP matrix = PROTECT(allocMatrix(INTSXP, 2, 2));
    for (int i = 0; i < 4; i++) INTEGER(matrix)[i] = i;
    SEXP dimnames = PROTECT(allocVector(VECSXP, 2));
    SEXP column = PROTECT(allocVector(STRSXP, 2));
    SET_STRING_ELT(column, 0, mkChar("c"));
    SET_STRING_ELT(column, 1, mkChar("d"));
    SET_VECTOR_ELT(dimnames, 1, column);
    setAttrib(matrix, R_DimNamesSymbol, dimnames);
    setAttrib(matrix, R_DimSymbol, R_NilValue);
    UNPROTECT(3);
    return ScalarInteger(length(ATTRIB(matrix)));
}

/* GNU R ends R_check_class_etc's table at its first empty string, as Matrix's tables do: the
   entry after it is never read, so a class named only there is not found (-1). */
SEXP rytest_check_class_table(void)
{
    static const char *valid[] = {"a", "b", "", "x"};
    SEXP object = PROTECT(allocVector(INTSXP, 1));
    setAttrib(object, R_ClassSymbol, mkString("x"));
    SEXP found = PROTECT(allocVector(INTSXP, 2));
    INTEGER(found)[0] = R_check_class_etc(object, valid);
    setAttrib(object, R_ClassSymbol, mkString("b"));
    INTEGER(found)[1] = R_check_class_etc(object, valid);
    UNPROTECT(2);
    return found;
}

/* GNU R installs an unreferenced dimnames list itself, so filling it afterwards shows. */
SEXP rytest_dimnames_filled_late(void)
{
    SEXP array = PROTECT(allocMatrix(INTSXP, 1, 2));
    SEXP dimnames = PROTECT(allocVector(VECSXP, 2));
    setAttrib(array, R_DimNamesSymbol, dimnames);
    SEXP column = PROTECT(allocVector(STRSXP, 2));
    SET_STRING_ELT(column, 0, mkChar("c"));
    SET_STRING_ELT(column, 1, mkChar("d"));
    SET_VECTOR_ELT(dimnames, 1, column);
    UNPROTECT(3);
    return VECTOR_ELT(getAttrib(array, R_DimNamesSymbol), 1);
}

/* GNU R installs the dim vector itself, so its names survive, as stars' C++ code expects. */
/* GNU R's dimgets removes only dimnames, so the object keeps its names, whatever the type of
   the dim vector. */
SEXP rytest_dim_keeps_names(void)
{
    SEXP vector = PROTECT(allocVector(REALSXP, 4));
    SEXP names = PROTECT(allocVector(STRSXP, 4));
    for (int i = 0; i < 4; i++) {
        REAL(vector)[i] = i;
        char name[2] = {(char) ('a' + i), 0};
        SET_STRING_ELT(names, i, mkChar(name));
    }
    setAttrib(vector, R_NamesSymbol, names);
    SEXP dim = PROTECT(allocVector(INTSXP, 2));
    INTEGER(dim)[0] = 2;
    INTEGER(dim)[1] = 2;
    setAttrib(vector, R_DimSymbol, dim);
    UNPROTECT(3);
    return getAttrib(vector, R_NamesSymbol);
}

SEXP rytest_named_dim(void)
{
    SEXP array = PROTECT(allocVector(REALSXP, 6));
    SEXP dim = PROTECT(allocVector(INTSXP, 2));
    INTEGER(dim)[0] = 2;
    INTEGER(dim)[1] = 3;
    SEXP names = PROTECT(allocVector(STRSXP, 2));
    SET_STRING_ELT(names, 0, mkChar("x"));
    SET_STRING_ELT(names, 1, mkChar("y"));
    setAttrib(dim, R_NamesSymbol, names);
    setAttrib(array, R_DimSymbol, dim);
    UNPROTECT(3);
    return getAttrib(getAttrib(array, R_DimSymbol), R_NamesSymbol);
}

/* udunits' ut_trim trims a string in place by moving its text forward and writing a NUL. */
SEXP rytest_trim_in_place(SEXP x)
{
    char *text = (char *) CHAR(STRING_ELT(x, 0));
    size_t start = strspn(text, " ");
    size_t length = strlen(text + start);
    memmove(text, text + start, length + 1);
    while (length > 0 && text[length - 1] == ' ')
        text[--length] = '\0';
    return x;
}

/* R_alloc. */

SEXP rytest_r_alloc(SEXP count)
{
    int n = asInteger(count);
    void *mark = vmaxget();
    int *block = (int *) R_alloc(n, sizeof(int));
    for (int i = 0; i < n; i++)
        block[i] = i;
    char *scratch = S_alloc(100, 1);
    for (int i = 0; i < 100; i++)
        if (scratch[i] != 0)
            error("S_alloc memory is not zeroed");
    double sum = 0;
    for (int i = 0; i < n; i++)
        sum += block[i];
    vmaxset(mark);
    char *kept = R_alloc(10, 1);
    strcpy(kept, "watermark");
    return ScalarReal(sum);
}

SEXP rytest_r_alloc_error(SEXP count)
{
    R_alloc(asInteger(count), 1);
    error("failing while holding R_alloc memory");
    return R_NilValue;
}

/* External pointers and finalizers. */

static int finalized = 0;

static void finalize_counter(SEXP pointer)
{
    /* Collect inside the finalizer: the dying key must stay valid until the finalizer returns. */
    allocVector(REALSXP, 1000);
    R_gc();
    if (TYPEOF(pointer) != EXTPTRSXP)
        error("the finalizer's key was collected");
    int *value = (int *) R_ExternalPtrAddr(pointer);
    if (value != NULL) {
        finalized += *value;
        free(value);
        R_ClearExternalPtr(pointer);
    }
}

SEXP rytest_external_ptr(SEXP weight)
{
    int *value = malloc(sizeof(int));
    *value = asInteger(weight);
    SEXP pointer = PROTECT(R_MakeExternalPtr(value, install("rytest_counter"), R_NilValue));
    R_RegisterCFinalizerEx(pointer, finalize_counter, FALSE);
    UNPROTECT(1);
    return pointer;
}

SEXP rytest_external_value(SEXP pointer)
{
    int *value = (int *) R_ExternalPtrAddr(pointer);
    if (TYPEOF(R_ExternalPtrTag(pointer)) != SYMSXP)
        error("the tag was lost");
    return ScalarInteger(value == NULL ? NA_INTEGER : *value);
}

/* Drops an external pointer and then allocates `count` temporaries. Only a native call's most
   recent handouts stay rooted, so a long enough loop lets the collection at its end finalize the
   pointer, while a short one keeps it. */
SEXP rytest_dropped_temporary(SEXP weight, SEXP count)
{
    int n = asInteger(count);
    int *value = malloc(sizeof(int));
    *value = asInteger(weight);
    SEXP pointer = R_MakeExternalPtr(value, R_NilValue, R_NilValue);
    R_RegisterCFinalizerEx(pointer, finalize_counter, FALSE);
    for (int i = 0; i < n; i++)
        allocVector(REALSXP, 8);
    R_gc();
    return R_NilValue;
}

SEXP rytest_finalized(void)
{
    return ScalarInteger(finalized);
}

/* ALTREP: a compact integer sequence start, start + 1, ... that materializes on demand. */

static R_altrep_class_t sequence_class;

static R_xlen_t sequence_length(SEXP x)
{
    return (R_xlen_t) REAL(R_altrep_data1(x))[1];
}

static int sequence_elt(SEXP x, R_xlen_t i)
{
    return (int) REAL(R_altrep_data1(x))[0] + (int) i;
}

static void *sequence_dataptr(SEXP x, Rboolean writable)
{
    SEXP data = R_altrep_data2(x);
    if (data == R_NilValue) {
        R_xlen_t n = sequence_length(x);
        data = PROTECT(allocVector(INTSXP, n));
        for (R_xlen_t i = 0; i < n; i++)
            INTEGER(data)[i] = sequence_elt(x, i);
        R_set_altrep_data2(x, data);
        UNPROTECT(1);
    }
    return DATAPTR(data);
}

static const void *sequence_dataptr_or_null(SEXP x)
{
    SEXP data = R_altrep_data2(x);
    return data == R_NilValue ? NULL : DATAPTR_RO(data);
}

static int sequence_is_sorted(SEXP x)
{
    return SORTED_INCR;
}

SEXP rytest_sequence(SEXP start, SEXP length)
{
    SEXP state = PROTECT(allocVector(REALSXP, 2));
    REAL(state)[0] = asReal(start);
    REAL(state)[1] = asReal(length);
    SEXP x = R_new_altrep(sequence_class, state, R_NilValue);
    UNPROTECT(1);
    return x;
}

SEXP rytest_sequence_info(SEXP x)
{
    SEXP info = PROTECT(allocVector(INTSXP, 6));
    INTEGER(info)[0] = ALTREP(x);
    INTEGER(info)[1] = DATAPTR_OR_NULL(x) != NULL;
    INTEGER(info)[2] = INTEGER_ELT(x, 2);
    INTEGER(info)[3] = INTEGER_IS_SORTED(x);
    INTEGER(info)[4] = INTEGER(x)[LENGTH(x) - 1];
    INTEGER(info)[5] = DATAPTR_OR_NULL(x) != NULL;
    UNPROTECT(1);
    return info;
}

/* Cross-package C callables. */

static SEXP twice(SEXP x)
{
    return ScalarReal(2 * asReal(x));
}

SEXP rytest_call_callable(SEXP x)
{
    SEXP (*function)(SEXP) = (SEXP (*)(SEXP)) R_GetCCallable("rytest", "twice");
    return function(x);
}

SEXP rytest_missing_callable(void)
{
    R_GetCCallable("nopkg", "nothing");
    return R_NilValue;
}

/* Strings and encodings. */

/* charIsASCII is public API in ry and in GNU R 4.5 and later; older GNU R headers have no public
   test, so the build against them scans the bytes instead. */
static int is_ascii(SEXP x)
{
#ifdef charIsASCII
    return charIsASCII(x);
#else
    for (const unsigned char *p = (const unsigned char *) CHAR(x); *p; p++)
        if (*p > 127)
            return 0;
    return 1;
#endif
}

SEXP rytest_strings(void)
{
    SEXP result = PROTECT(allocVector(STRSXP, 6));
    const char latin1[] = { 'c', 'a', 'f', (char) 0xe9, 0 };
    SEXP from_latin1 = mkCharCE(latin1, CE_LATIN1);
    SET_STRING_ELT(result, 0, mkCharCE(translateCharUTF8(from_latin1), CE_UTF8));
    SET_STRING_ELT(result, 1, mkChar(getCharCE(from_latin1) == CE_LATIN1 ? "latin1" : "other"));
    SET_STRING_ELT(result, 2, mkChar(is_ascii(mkChar("plain")) ? "ascii" : "not ascii"));
    SET_STRING_ELT(result, 3, mkChar(mkChar("same") == mkCharCE("same", CE_UTF8) ? "interned" : "copied"));
    SET_STRING_ELT(result, 4, NA_STRING);
    SET_STRING_ELT(result, 5, mkCharLen("truncated", 5));
    UNPROTECT(1);
    return result;
}

SEXP rytest_embedded_nul(void)
{
    return mkCharLen("a\0b", 3);
}

/* Coercion, attributes, environments. */

SEXP rytest_coerce(SEXP x, SEXP type)
{
    return coerceVector(x, (SEXPTYPE) asInteger(type));
}

SEXP rytest_matrix(SEXP rows, SEXP columns)
{
    int r = asInteger(rows), c = asInteger(columns);
    SEXP m = PROTECT(allocMatrix(REALSXP, r, c));
    for (int i = 0; i < r * c; i++)
        REAL(m)[i] = i;
    SEXP klass = PROTECT(mkString("rytest_matrix"));
    classgets(m, klass);
    SEXP out = PROTECT(allocVector(INTSXP, 4));
    INTEGER(out)[0] = nrows(m);
    INTEGER(out)[1] = ncols(m);
    INTEGER(out)[2] = isMatrix(m);
    INTEGER(out)[3] = inherits(m, "rytest_matrix") && OBJECT(m);
    UNPROTECT(3);
    return out;
}

/* nrows() and ncols() of any object. */
SEXP rytest_extents(SEXP x)
{
    SEXP out = PROTECT(allocVector(INTSXP, 2));
    INTEGER(out)[0] = nrows(x);
    INTEGER(out)[1] = ncols(x);
    UNPROTECT(1);
    return out;
}

SEXP rytest_environment(void)
{
    SEXP env = PROTECT(R_NewEnv(R_GlobalEnv, TRUE, 0));
    SEXP x = install("x");
    defineVar(x, ScalarInteger(7), env);
    SEXP out = PROTECT(allocVector(INTSXP, 5));
    INTEGER(out)[0] = asInteger(findVarInFrame(env, x));
    INTEGER(out)[1] = R_existsVarInFrame(env, install("y"));
    defineVar(install("y"), ScalarInteger(8), R_GlobalEnv);
    INTEGER(out)[2] = asInteger(findVar(install("y"), env));
    R_removeVarFromFrame(x, env);
    INTEGER(out)[3] = findVarInFrame(env, x) == R_UnboundValue;
    INTEGER(out)[4] = ENCLOS(env) == R_GlobalEnv;
    UNPROTECT(2);
    return out;
}

/* R_getVarEx() hands back its last argument for an unbound name, and Rcpp passes a C NULL
   there to ask whether a binding exists. */
SEXP rytest_get_var(void)
{
    SEXP env = PROTECT(R_NewEnv(R_EmptyEnv, TRUE, 0));
    SEXP bound = install("rytest.bound"), unbound = install("rytest.unbound");
    defineVar(bound, ScalarInteger(7), env);
    SEXP child = PROTECT(R_NewEnv(env, TRUE, 0));
    SEXP out = PROTECT(allocVector(INTSXP, 7));
    INTEGER(out)[0] = R_getVarEx(unbound, env, FALSE, NULL) == NULL;
    INTEGER(out)[1] = R_getVarEx(unbound, child, TRUE, NULL) == NULL;
    INTEGER(out)[2] = R_getVarEx(unbound, env, FALSE, R_UnboundValue) == R_UnboundValue;
    INTEGER(out)[3] = R_getVarEx(unbound, env, FALSE, R_NilValue) == R_NilValue;
    INTEGER(out)[4] = asInteger(R_getVarEx(bound, env, FALSE, NULL));
    INTEGER(out)[5] = R_getVarEx(bound, child, FALSE, NULL) == NULL;
    INTEGER(out)[6] = asInteger(R_getVar(bound, child, TRUE));
    UNPROTECT(3);
    return out;
}

/* The entry points GNU R lets C code call with a C NULL: eval refuses a NULL environment
   unless the expression evaluates to itself, R_tryEval evaluates in the global environment,
   R_ParseEvalString returns the expression unevaluated, and R_do_new_object
   refuses a NULL class definition. */
SEXP rytest_null_eval(void)
{
    return eval(install("pi"), NULL);
}

SEXP rytest_null_try_eval(void)
{
    int failed = 0;
    defineVar(install("rytest.global"), ScalarInteger(9), R_GlobalEnv);
    SEXP value = R_tryEvalSilent(install("rytest.global"), NULL, &failed);
    int global = value == NULL ? -1 : asInteger(value);
    int constant = asInteger(eval(ScalarInteger(4), NULL));
    SEXP parsed = PROTECT(R_ParseEvalString("1 + 2", NULL));
    SEXP out = PROTECT(allocVector(INTSXP, 4));
    INTEGER(out)[0] = failed;
    INTEGER(out)[1] = global;
    INTEGER(out)[2] = TYPEOF(parsed) == LANGSXP && length(parsed) == 3;
    INTEGER(out)[3] = constant;
    UNPROTECT(2);
    return out;
}

SEXP rytest_null_new_object(void)
{
    return R_do_new_object(NULL);
}

SEXP rytest_get_var_unbound(void)
{
    return R_getVar(install("rytest.unbound"), R_EmptyEnv, TRUE);
}

SEXP rytest_duplicate(SEXP x)
{
    SEXP copy = PROTECT(duplicate(x));
    if (TYPEOF(copy) == REALSXP && XLENGTH(copy) > 0)
        REAL(copy)[0] = -1;
    SEXP out = PROTECT(allocVector(VECSXP, 2));
    SET_VECTOR_ELT(out, 0, x);
    SET_VECTOR_ELT(out, 1, copy);
    UNPROTECT(2);
    return out;
}

SEXP rytest_identical(SEXP x, SEXP y)
{
    return ScalarLogical(R_compute_identical(x, y, 16));
}

/* The random number generator, through .Random.seed as packages use it. */

SEXP rytest_unif(SEXP count)
{
    int n = asInteger(count);
    SEXP out = PROTECT(allocVector(REALSXP, n));
    GetRNGstate();
    for (int i = 0; i < n; i++)
        REAL(out)[i] = unif_rand();
    PutRNGstate();
    UNPROTECT(1);
    return out;
}

SEXP rytest_sample(SEXP range, SEXP count)
{
    int n = asInteger(count);
    SEXP out = PROTECT(allocVector(INTSXP, n));
    GetRNGstate();
    for (int i = 0; i < n; i++)
        INTEGER(out)[i] = (int) R_unif_index(asReal(range)) + 1;
    PutRNGstate();
    UNPROTECT(1);
    return out;
}

/* R_maphashC with a callback that removes every later entry and then collects: the entries
   still to be visited must survive, because the walk promised to visit them. Returns how many
   visited entries were not the integer key and string value stored. */
static R_hashtab_type maphash_table;
static int maphash_visits;
static int maphash_corrupt;

static SEXP maphash_visit(SEXP key, SEXP value, void *data)
{
    (void) data;
    if (maphash_visits++ == 0) {
        for (int i = 0; i < 50; i++)
            R_remhash(maphash_table, PROTECT(ScalarInteger(i))), UNPROTECT(1);
        for (int i = 0; i < 2000; i++)
            allocVector(INTSXP, 1000);
        R_gc();
        for (int i = 0; i < 2000; i++)
            INTEGER(allocVector(INTSXP, 4))[0] = -777;
        return NULL;
    }
    if (TYPEOF(key) != INTSXP || TYPEOF(value) != STRSXP ||
        strncmp(CHAR(STRING_ELT(value, 0)), "v", 1) != 0)
        maphash_corrupt++;
    return NULL;
}

/* The table is filled in one call and walked in another, because everything a call allocates
   stays reachable until that call returns. */
SEXP rytest_maphash_fill(void)
{
    maphash_table = R_mkhashtab(HT_TYPE_IDENTICAL, 0);
    R_PreserveObject(R_HashtabSEXP(maphash_table));
    for (int i = 0; i < 50; i++) {
        char text[16];
        snprintf(text, sizeof text, "v%d", i);
        R_sethash(maphash_table, PROTECT(ScalarInteger(i)), PROTECT(mkString(text)));
        UNPROTECT(2);
    }
    return R_NilValue;
}

SEXP rytest_maphash(void)
{
    maphash_visits = 0;
    maphash_corrupt = 0;
    R_maphashC(maphash_table, maphash_visit, NULL);
    R_ReleaseObject(R_HashtabSEXP(maphash_table));
    return ScalarInteger(maphash_visits == 50 ? maphash_corrupt : -1);
}

/* The non-header entry points GNU R exports and packages call anyway, and the formatting
   API of R_ext/PrtUtil.h. Each result is one string, so a mismatch names the step. */

typedef struct {
    char *data;
    size_t bufsize;
    size_t defaultSize;
} StringBuffer;

typedef struct {
    void *cell;
} VarLoc;

void *R_AllocStringBuffer(size_t blen, StringBuffer *buf);
void R_FreeStringBuffer(StringBuffer *buf);
SEXP R_findVar(SEXP symbol, SEXP rho);
SEXP R_findVarInFrame(SEXP rho, SEXP symbol);
VarLoc R_findVarLocInFrame(SEXP rho, SEXP symbol);
SEXP R_GetVarLocValue(VarLoc loc);
SEXP R_GetVarLocSymbol(VarLoc loc);
void R_SetVarLocValue(VarLoc loc, SEXP value);
int utf8clen(char c);

SEXP rytest_api_extras(void)
{
    char text[200];
    SEXP out = PROTECT(allocVector(STRSXP, 7));

    double values[] = {1.5, 100, 0.25};
    int w, d, e;
    formatReal(values, 3, &w, &d, &e, 0);
    snprintf(text, sizeof text, "%d %d %d [%s]", w, d, e, EncodeReal0(values[0], w, d, e, "."));
    SET_STRING_ELT(out, 0, mkChar(text));

    double tiny[] = {1e-10, 2};
    formatReal(tiny, 2, &w, &d, &e, 0);
    snprintf(text, sizeof text, "%d %d %d [%s]", w, d, e, EncodeReal0(tiny[0], w, d, e, "."));
    SET_STRING_ELT(out, 1, mkChar(text));

    SEXP env = PROTECT(R_NewEnv(R_GlobalEnv, FALSE, 0));
    SEXP symbol = install("ry_extras_value");
    defineVar(symbol, PROTECT(ScalarInteger(41)), env);
    VarLoc loc = R_findVarLocInFrame(env, symbol);
    int before = INTEGER(R_GetVarLocValue(loc))[0];
    R_SetVarLocValue(loc, PROTECT(ScalarInteger(42)));
    snprintf(text, sizeof text, "%d %d %s %d", before,
             INTEGER(R_findVar(symbol, env))[0], CHAR(PRINTNAME(R_GetVarLocSymbol(loc))),
             R_findVarLocInFrame(env, install("ry_extras_absent")).cell == NULL);
    SET_STRING_ELT(out, 2, mkChar(text));
    snprintf(text, sizeof text, "%d",
             R_findVarInFrame(env, install("ry_extras_absent")) == R_UnboundValue);
    SET_STRING_ELT(out, 3, mkChar(text));

    snprintf(text, sizeof text, "%d %d %d %d", utf8clen('a'), utf8clen((char) 0xC3),
             utf8clen((char) 0xE2), utf8clen((char) 0xF0));
    SET_STRING_ELT(out, 4, mkChar(text));

    StringBuffer buffer = {NULL, 0, 16};
    char *data = R_AllocStringBuffer(100, &buffer);
    snprintf(data, buffer.bufsize, "grown");
    snprintf(text, sizeof text, "%s %d", data, buffer.bufsize > 100);
    R_FreeStringBuffer(&buffer);
    SET_STRING_ELT(out, 5, mkChar(text));

    snprintf(text, sizeof text, "%s %s", EncodeInteger(7, 3), EncodeLogical(0, 6));
    SET_STRING_ELT(out, 6, mkChar(text));

    UNPROTECT(4);
    return out;
}

/* Compares every inline accessor of Rinternals.h with its out-of-line libR function on x, and
 * names the first one that disagrees, or returns "" when all agree. Parenthesizing the name,
 * as in `(INTEGER)(x)`, suppresses the function-like macro and calls libR. */
#define AGREE(label, inline_value, library_value)                                              \
    do {                                                                                       \
        if ((inline_value) != (library_value))                                                 \
            return mkString(label);                                                            \
    } while (0)

/* The type of x as the inline TYPEOF compiled into a package and as libR's function report it. */
SEXP rytest_types(SEXP x)
{
    SEXP out = PROTECT(allocVector(INTSXP, 2));
    INTEGER(out)[0] = TYPEOF(x);
    INTEGER(out)[1] = (TYPEOF)(x);
    UNPROTECT(1);
    return out;
}

static SEXP cell_agreement(SEXP x)
{
    AGREE("CAR", CAR(x), (CAR)(x));
    AGREE("CDR", CDR(x), (CDR)(x));
    AGREE("TAG", TAG(x), (TAG)(x));
    AGREE("CADR", CADR(x), (CADR)(x));
    AGREE("CDDR", CDDR(x), (CDDR)(x));
    AGREE("CADDR", CADDR(x), (CADDR)(x));
    return NULL;
}

SEXP rytest_accessor_agreement(SEXP x)
{
    AGREE("TYPEOF", TYPEOF(x), (TYPEOF)(x));
    AGREE("Rf_isNull", Rf_isNull(x), (Rf_isNull)(x));
    AGREE("Rf_length", Rf_length(x), (Rf_length)(x));
    AGREE("Rf_xlength", Rf_xlength(x), (Rf_xlength)(x));
    int kind = TYPEOF(x);
    if (kind == LISTSXP || kind == LANGSXP) {
        for (SEXP cell = x; cell != R_NilValue; cell = (CDR)(cell)) {
            SEXP disagreement = cell_agreement(cell);
            if (disagreement != NULL)
                return disagreement;
        }
        return mkString("");
    }
    if (kind == NILSXP)
        return mkString("");
    AGREE("XLENGTH", XLENGTH(x), (XLENGTH)(x));
    AGREE("LENGTH", LENGTH(x), (LENGTH)(x));
    R_xlen_t n = (XLENGTH)(x);
    int altrep = ALTREP(x);
    switch (kind) {
    case LGLSXP:
        if (!altrep) {
            AGREE("LOGICAL", LOGICAL(x), (LOGICAL)(x));
            AGREE("DATAPTR", DATAPTR(x), (DATAPTR)(x));
        }
        AGREE("LOGICAL_RO", LOGICAL_RO(x), (LOGICAL_RO)(x));
        for (R_xlen_t i = 0; i < n; i++)
            AGREE("LOGICAL_ELT", LOGICAL_ELT(x, i), (LOGICAL_ELT)(x, i));
        break;
    case INTSXP:
        if (!altrep) {
            AGREE("INTEGER", INTEGER(x), (INTEGER)(x));
            AGREE("DATAPTR", DATAPTR(x), (DATAPTR)(x));
        }
        for (R_xlen_t i = 0; i < n; i++)
            AGREE("INTEGER_ELT", INTEGER_ELT(x, i), (INTEGER_ELT)(x, i));
        AGREE("INTEGER_RO", INTEGER_RO(x), (INTEGER_RO)(x));
        break;
    case REALSXP:
        if (!altrep) {
            AGREE("REAL", REAL(x), (REAL)(x));
            AGREE("DATAPTR", DATAPTR(x), (DATAPTR)(x));
        }
        AGREE("REAL_RO", REAL_RO(x), (REAL_RO)(x));
        for (R_xlen_t i = 0; i < n; i++) {
            double inline_value = REAL_ELT(x, i), library_value = (REAL_ELT)(x, i);
            AGREE("REAL_ELT", memcmp(&inline_value, &library_value, sizeof(double)), 0);
        }
        break;
    case CPLXSXP:
        if (!altrep) {
            AGREE("COMPLEX", COMPLEX(x), (COMPLEX)(x));
            AGREE("DATAPTR", DATAPTR(x), (DATAPTR)(x));
        }
        AGREE("COMPLEX_RO", COMPLEX_RO(x), (COMPLEX_RO)(x));
        for (R_xlen_t i = 0; i < n; i++) {
            Rcomplex inline_value = COMPLEX_ELT(x, i), library_value = (COMPLEX_ELT)(x, i);
            AGREE("COMPLEX_ELT", memcmp(&inline_value, &library_value, sizeof(Rcomplex)), 0);
        }
        break;
    case RAWSXP:
        if (!altrep) {
            AGREE("RAW", RAW(x), (RAW)(x));
            AGREE("DATAPTR", DATAPTR(x), (DATAPTR)(x));
        }
        AGREE("RAW_RO", RAW_RO(x), (RAW_RO)(x));
        for (R_xlen_t i = 0; i < n; i++)
            AGREE("RAW_ELT", RAW_ELT(x, i), (RAW_ELT)(x, i));
        break;
    case STRSXP:
        AGREE("STRING_PTR_RO", STRING_PTR_RO(x), (STRING_PTR_RO)(x));
        AGREE("DATAPTR_RO", DATAPTR_RO(x), (DATAPTR_RO)(x));
        for (R_xlen_t i = 0; i < n; i++) {
            SEXP element = STRING_ELT(x, i);
            AGREE("STRING_ELT", element, (STRING_ELT)(x, i));
            AGREE("R_CHAR", R_CHAR(element), (R_CHAR)(element));
            AGREE("CHARSXP LENGTH", LENGTH(element), (LENGTH)(element));
        }
        break;
    case VECSXP:
    case EXPRSXP:
        AGREE("DATAPTR_RO", DATAPTR_RO(x), (DATAPTR_RO)(x));
        for (R_xlen_t i = 0; i < n; i++) {
            AGREE("VECTOR_ELT", VECTOR_ELT(x, i), (VECTOR_ELT)(x, i));
            SEXP nested = rytest_accessor_agreement((VECTOR_ELT)(x, i));
            if (CHAR((STRING_ELT)(nested, 0))[0] != '\0')
                return nested;
        }
        break;
    }
    return mkString("");
}

/* Walks FRAME(env) unprotected after many more handouts than the window keeps and a collection,
 * as code correct under GNU R may, since there the pairlist is the environment's own. Returns
 * the value bound to `a`, or NA when the snapshot was collected and its cells reused. */
SEXP rytest_frame_lifetime(SEXP count)
{
    SEXP env = PROTECT(R_NewEnv(R_EmptyEnv, FALSE, 0));
    defineVar(install("a"), ScalarInteger(7), env);
    SEXP frame = FRAME(env);
    for (int i = 0; i < asInteger(count); i++)
        ScalarInteger(i);
    R_gc();
    for (int i = 0; i < asInteger(count); i++)
        CONS(R_NilValue, R_NilValue);
    int value = NA_INTEGER;
    for (SEXP cell = frame; cell != R_NilValue; cell = CDR(cell))
        if (TAG(cell) == install("a") && TYPEOF(CAR(cell)) == INTSXP)
            value = INTEGER(CAR(cell))[0];
    UNPROTECT(1);
    return ScalarInteger(value);
}

/* Interrupts. */

/* rlang's interrupt(): GNU R's onintr, which leaves the interrupt pending while interrupts are
   suspended. */
SEXP rytest_interrupt(void)
{
    Rf_onintr();
    return R_NilValue;
}

static int suspended_progress = 0;

/* An interrupt raised between BEGIN_SUSPEND_INTERRUPTS and END_SUSPEND_INTERRUPTS survives a
   check inside the pair and is delivered by END_SUSPEND_INTERRUPTS. */
SEXP rytest_suspended_interrupt(void)
{
    suspended_progress = 0;
    BEGIN_SUSPEND_INTERRUPTS {
        Rf_onintr();
        R_CheckUserInterrupt();
        suspended_progress = 1;
    } END_SUSPEND_INTERRUPTS;
    suspended_progress = 2;
    return R_NilValue;
}

SEXP rytest_suspended_progress(void)
{
    return ScalarInteger(suspended_progress);
}

/* An error that leaves BEGIN_SUSPEND_INTERRUPTS without its END. */
SEXP rytest_suspended_error(void)
{
    BEGIN_SUSPEND_INTERRUPTS {
        error("failed while interrupts were suspended");
    } END_SUSPEND_INTERRUPTS;
    return R_NilValue;
}

/* Native code reading the environment of a closure an R function defined: `name`'s binding in
   CLOENV(fn), or NULL when the environment does not bind it. */
SEXP rytest_closure_lookup(SEXP fn, SEXP name)
{
    SEXP env = CLOENV(fn);
    SEXP value = Rf_findVarInFrame(env, Rf_installChar(STRING_ELT(name, 0)));
    return value == R_UnboundValue ? R_NilValue : value;
}

/* A callback native state keeps past the call that registered it, preserved as an R package's
   C code keeps one, and run later. */
static SEXP kept_callback = NULL;

SEXP rytest_keep_callback(SEXP fn)
{
    if (kept_callback != NULL)
        R_ReleaseObject(kept_callback);
    R_PreserveObject(fn);
    kept_callback = fn;
    return R_NilValue;
}

SEXP rytest_run_callback(void)
{
    if (kept_callback == NULL)
        return R_NilValue;
    SEXP call = PROTECT(Rf_lang1(kept_callback));
    SEXP value = Rf_eval(call, R_GlobalEnv);
    UNPROTECT(1);
    return value;
}

/* A promise native state takes from a variable of `env` and keeps past the call whose frame
   that environment stands for, then forces. */
static SEXP kept_promise = NULL;

SEXP rytest_keep_promise(SEXP env, SEXP name)
{
    SEXP value = Rf_findVarInFrame(env, Rf_installChar(STRING_ELT(name, 0)));
    if (kept_promise != NULL)
        R_ReleaseObject(kept_promise);
    R_PreserveObject(value);
    kept_promise = value;
    return Rf_ScalarInteger(TYPEOF(value));
}

SEXP rytest_force_promise(void)
{
    return kept_promise == NULL ? R_NilValue : Rf_eval(kept_promise, R_GlobalEnv);
}

/* What C code sees of the variable `name` of `env`, or of the first item when it is `...`: its
   type and, for a promise, the type of `PRENV` and `LEVELS`, or -1 for each. */
SEXP rytest_promise_fields(SEXP env, SEXP name)
{
    SEXP value = Rf_findVarInFrame(env, Rf_installChar(STRING_ELT(name, 0)));
    if (TYPEOF(value) == DOTSXP)
        value = CAR(value);
    SEXP fields = PROTECT(Rf_allocVector(INTSXP, 3));
    INTEGER(fields)[0] = TYPEOF(value);
    INTEGER(fields)[1] = TYPEOF(value) == PROMSXP ? TYPEOF(PRENV(value)) : -1;
    INTEGER(fields)[2] = TYPEOF(value) == PROMSXP ? LEVELS(value) : -1;
    UNPROTECT(1);
    return fields;
}

/* The hot API entry points, one per operation code, for the fuzz that runs each of them on its
   direct path and on its slow path and compares what they leave behind. */

static SEXP attribute_tags(SEXP x)
{
    int count = 0;
    for (SEXP cell = ATTRIB(x); cell != R_NilValue; cell = CDR(cell))
        count++;
    SEXP tags = PROTECT(allocVector(STRSXP, count));
    int index = 0;
    for (SEXP cell = ATTRIB(x); cell != R_NilValue; cell = CDR(cell))
        SET_STRING_ELT(tags, index++, PRINTNAME(TAG(cell)));
    UNPROTECT(1);
    return tags;
}

/* A resizable copy of `a` with `INTEGER(b)[0]` spare slots, resized to `INTEGER(b)[1]` and then
   to `INTEGER(b)[2]`, the way data.table over-allocates a table and shrinks it. The second
   element says whether every slot the second resize exposed holds the empty value. */
static SEXP resizable_round_trip(SEXP a, SEXP b)
{
    int type = TYPEOF(a);
    R_xlen_t length = isVector(a) ? XLENGTH(a) : 0;
    SEXP x = PROTECT(R_allocResizableVector(type, length + INTEGER(b)[0]));
    for (R_xlen_t i = 0; i < length; i++) {
        switch (type) {
        case STRSXP: SET_STRING_ELT(x, i, STRING_ELT(a, i)); break;
        case VECSXP: SET_VECTOR_ELT(x, i, VECTOR_ELT(a, i)); break;
        case LGLSXP: LOGICAL(x)[i] = LOGICAL(a)[i]; break;
        case INTSXP: INTEGER(x)[i] = INTEGER(a)[i]; break;
        case REALSXP: REAL(x)[i] = REAL(a)[i]; break;
        default: break;
        }
    }
    DUPLICATE_ATTRIB(x, a);
    R_resizeVector(x, INTEGER(b)[1]);
    R_xlen_t shrunk = XLENGTH(x);
    R_resizeVector(x, INTEGER(b)[2]);
    int empty = 1;
    for (R_xlen_t i = shrunk; i < XLENGTH(x); i++) {
        switch (type) {
        case STRSXP: empty &= STRING_ELT(x, i) == R_BlankString; break;
        case VECSXP: empty &= VECTOR_ELT(x, i) == R_NilValue; break;
        case LGLSXP: empty &= LOGICAL(x)[i] == 0; break;
        case INTSXP: empty &= INTEGER(x)[i] == 0; break;
        case REALSXP: empty &= REAL(x)[i] == 0; break;
        default: break;
        }
    }
    SEXP result = PROTECT(allocVector(VECSXP, 2));
    SET_VECTOR_ELT(result, 0, x);
    SET_VECTOR_ELT(result, 1, ScalarLogical(empty));
    UNPROTECT(2);
    return result;
}

/* Whether `copy` reuses a cell or a vector of `original` that a deep copy must allocate afresh,
   which would let a write through the copy reach the original. */
static int shares_storage(SEXP copy, SEXP original)
{
    switch (TYPEOF(original)) {
    case LISTSXP: case LANGSXP: case DOTSXP:
        for (; TYPEOF(original) == LISTSXP || TYPEOF(original) == LANGSXP
                 || TYPEOF(original) == DOTSXP;
             original = CDR(original), copy = CDR(copy)) {
            if (copy == original || shares_storage(CAR(copy), CAR(original)))
                return 1;
        }
        return 0;
    case LGLSXP: case INTSXP: case REALSXP: case CPLXSXP: case RAWSXP: case STRSXP:
        return !ALTREP(original) && copy == original;
    case VECSXP: case EXPRSXP:
        if (ALTREP(original))
            return 0;
        if (copy == original)
            return 1;
        for (R_xlen_t i = 0; i < XLENGTH(original); i++)
            if (shares_storage(VECTOR_ELT(copy, i), VECTOR_ELT(original, i)))
                return 1;
        return 0;
    default:
        return 0;
    }
}

/* `Rf_duplicate(a)`, and whether the copy keeps clear of `a`'s storage. */
static SEXP duplicate_checked(SEXP a)
{
    SEXP copy = PROTECT(Rf_duplicate(a));
    SEXP result = PROTECT(allocVector(VECSXP, 2));
    SET_VECTOR_ELT(result, 0, copy);
    SET_VECTOR_ELT(result, 1, ScalarLogical(!shares_storage(copy, a)));
    UNPROTECT(2);
    return result;
}

/* The environment accessors that check what they read: `op` picks one, `x` is the `...`
   index or the binding's symbol. */
SEXP rytest_env_accessor(SEXP op, SEXP env, SEXP x)
{
    switch (INTEGER(op)[0]) {
    case 0: return R_DotDelayedExpression(asInteger(x), env);
    case 1: return R_DotDelayedEnvironment(asInteger(x), env);
    case 2: return R_DotForcedExpression(asInteger(x), env);
    case 3: return ScalarLogical(R_DotsExist(env));
    case 4: return R_DelayedBindingExpression(x, env);
    case 5: return R_ForcedBindingExpression(x, env);
    case 6: return R_ActiveBindingFunction(x, env);
    default: return ScalarInteger(R_GetBindingType(x, env));
    }
}

SEXP rytest_api_op(SEXP op, SEXP a, SEXP b, SEXP c)
{
    SEXP result;
    switch (INTEGER(op)[0]) {
    case 0: result = Rf_setAttrib(a, b, c); break;
    case 1: result = Rf_getAttrib(a, b); break;
    case 2: result = ScalarInteger(Rf_nrows(a)); break;
    case 3: result = ScalarInteger(Rf_ncols(a)); break;
    case 4: result = ScalarInteger(Rf_asLogical(a)); break;
    case 5: result = ScalarInteger(Rf_asInteger(a)); break;
    case 6: result = ScalarReal(Rf_asReal(a)); break;
    case 7: result = ScalarLogical(Rf_inherits(a, CHAR(STRING_ELT(b, 0)))); break;
    case 8: result = Rf_lang3(a, b, c); break;
    case 9: result = Rf_list3(a, b, c); break;
    case 10: result = Rf_cons(a, b); break;
    case 11: result = Rf_lcons(a, b); break;
    case 12: result = ScalarString(STRING_ELT(a, 0)); break;
    case 13: result = mkString(CHAR(STRING_ELT(a, 0))); break;
    case 14: result = Rf_install(CHAR(STRING_ELT(a, 0))); break;
    case 15: result = ScalarLogical(LENGTH(Rf_allocVector(INTEGER(a)[0], INTEGER(b)[0]))); break;
    case 16: result = ScalarLogical(Rf_asLogical(Rf_GetOption1(Rf_install("rytest.option")))); break;
    case 17: result = SETCAR(a, b); break;
    case 18: result = SETCADR(a, b); break;
    case 19: result = SETCDR(a, b); break;
    case 20: SET_TAG(a, b); result = R_NilValue; break;
    case 21: result = ScalarLogical(R_existsVarInFrame(a, b)); break;
    case 22: result = R_DelayedBindingExpression(b, a); break;
    case 23: result = R_DelayedBindingEnvironment(b, a); break;
    case 24: result = ScalarInteger(R_GetBindingType(b, a)); break;
    case 25:
        switch (INTEGER(b)[0]) {
        case 0: result = classgets(a, c); break;
        case 1: result = namesgets(a, c); break;
        case 2: result = dimgets(a, c); break;
        default: result = dimnamesgets(a, c);
        }
        break;
    case 26: result = resizable_round_trip(a, b); break;
    case 27: result = duplicate_checked(a); break;
    default: result = R_NilValue;
    }
    PROTECT(result);
    SEXP outcome = PROTECT(allocVector(VECSXP, 4));
    SET_VECTOR_ELT(outcome, 0, result);
    SET_VECTOR_ELT(outcome, 1, a);
    SET_VECTOR_ELT(outcome, 2, attribute_tags(a));
    SET_VECTOR_ELT(outcome, 3, ScalarLogical(OBJECT(a) != 0));
    UNPROTECT(2);
    return outcome;
}

/* Loops over one hot API entry point each, so a profiler can count the instructions a call
   costs: `bench_` functions are what the instruction-count test measures. Each loop repeats the
   same call, so the setup before it is a small, fixed share. */

#define BENCH __attribute__((noinline)) static void

BENCH bench_set_attrib_symbol(int count)
{
    SEXP x = PROTECT(allocVector(REALSXP, 4));
    SEXP name = install("rytest.tag");
    SEXP value = PROTECT(ScalarInteger(1));
    for (int i = 0; i < count; i++)
        setAttrib(x, name, value);
    UNPROTECT(2);
}

BENCH bench_set_attrib_class(int count)
{
    SEXP x = PROTECT(allocVector(REALSXP, 4));
    SEXP value = PROTECT(mkString("rytest_class"));
    for (int i = 0; i < count; i++)
        setAttrib(x, R_ClassSymbol, value);
    UNPROTECT(2);
}

BENCH bench_set_attrib_dim(int count)
{
    SEXP x = PROTECT(allocVector(REALSXP, 6));
    SEXP value = PROTECT(allocVector(INTSXP, 2));
    INTEGER(value)[0] = 2;
    INTEGER(value)[1] = 3;
    for (int i = 0; i < count; i++)
        setAttrib(x, R_DimSymbol, value);
    UNPROTECT(2);
}

BENCH bench_set_attrib_dimnames(int count)
{
    SEXP x = PROTECT(allocMatrix(REALSXP, 2, 1));
    SEXP value = PROTECT(allocVector(VECSXP, 2));
    SEXP rows = allocVector(STRSXP, 2);
    SET_VECTOR_ELT(value, 0, rows);
    SET_STRING_ELT(rows, 0, mkChar("a"));
    SET_STRING_ELT(rows, 1, mkChar("b"));
    for (int i = 0; i < count; i++)
        setAttrib(x, R_DimNamesSymbol, value);
    UNPROTECT(2);
}

BENCH bench_set_attrib_names(int count)
{
    SEXP x = PROTECT(allocVector(REALSXP, 1));
    SEXP value = PROTECT(mkString("a"));
    for (int i = 0; i < count; i++)
        setAttrib(x, R_NamesSymbol, value);
    UNPROTECT(2);
}

BENCH bench_get_attrib(int count)
{
    SEXP x = PROTECT(allocMatrix(REALSXP, 2, 2));
    int sum = 0;
    for (int i = 0; i < count; i++)
        sum += LENGTH(getAttrib(x, R_DimSymbol));
    UNPROTECT(1);
    if (sum < 0) Rprintf("unreachable\n");
}

BENCH bench_alloc_vector(int count)
{
    for (int i = 0; i < count; i++)
        allocVector(REALSXP, 4);
}

BENCH bench_scalar_integer(int count)
{
    for (int i = 0; i < count; i++)
        ScalarInteger(i);
}

BENCH bench_scalar_logical(int count)
{
    for (int i = 0; i < count; i++)
        ScalarLogical(i & 1);
}

BENCH bench_mk_string(int count)
{
    for (int i = 0; i < count; i++)
        mkString("rytest");
}

BENCH bench_install(int count)
{
    for (int i = 0; i < count; i++)
        install("rytest.symbol");
}

BENCH bench_nrows_ncols(int count)
{
    SEXP x = PROTECT(allocMatrix(REALSXP, 2, 3));
    int sum = 0;
    for (int i = 0; i < count; i++)
        sum += nrows(x) + ncols(x);
    UNPROTECT(1);
    if (sum < 0) Rprintf("unreachable\n");
}

BENCH bench_lang2(int count)
{
    SEXP f = install("rytest.f");
    SEXP x = PROTECT(ScalarInteger(1));
    for (int i = 0; i < count; i++)
        lang2(f, x);
    UNPROTECT(1);
}

BENCH bench_cons(int count)
{
    SEXP x = PROTECT(ScalarInteger(1));
    for (int i = 0; i < count; i++)
        CONS(x, R_NilValue);
    UNPROTECT(1);
}

BENCH bench_as_scalars(int count)
{
    SEXP x = PROTECT(ScalarReal(2.0));
    double sum = 0;
    for (int i = 0; i < count; i++)
        sum += asLogical(x) + asInteger(x) + asReal(x);
    UNPROTECT(1);
    if (sum < 0) Rprintf("unreachable\n");
}

BENCH bench_inherits(int count)
{
    SEXP x = PROTECT(allocVector(REALSXP, 1));
    SEXP classes = PROTECT(allocVector(STRSXP, 2));
    SET_STRING_ELT(classes, 0, mkChar("first"));
    SET_STRING_ELT(classes, 1, mkChar("second"));
    setAttrib(x, R_ClassSymbol, classes);
    int sum = 0;
    for (int i = 0; i < count; i++)
        sum += inherits(x, "second");
    UNPROTECT(2);
    if (sum < 0) Rprintf("unreachable\n");
}

BENCH bench_protect_with_index(int count)
{
    PROTECT_INDEX index;
    SEXP x = R_NilValue;
    PROTECT_WITH_INDEX(x, &index);
    for (int i = 0; i < count; i++)
        REPROTECT(x, index);
    UNPROTECT(1);
}

BENCH bench_char_is_ascii(int count)
{
    SEXP text = mkChar("rytest");
    int sum = 0;
    for (int i = 0; i < count; i++)
        sum += Rf_charIsASCII(text) + Rf_charIsUTF8(text);
    if (sum < 0) Rprintf("unreachable\n");
}

BENCH bench_external_ptr_addr(int count)
{
    SEXP pointer = PROTECT(R_MakeExternalPtr(&count, R_NilValue, R_NilValue));
    intptr_t sum = 0;
    for (int i = 0; i < count; i++)
        sum += (intptr_t) R_ExternalPtrAddr(pointer);
    UNPROTECT(1);
    if (sum == 1) Rprintf("unreachable\n");
}

BENCH bench_get_option(int count)
{
    SEXP tag = install("digits");
    int sum = 0;
    for (int i = 0; i < count; i++)
        sum += GetOption1(tag) == R_NilValue;
    if (sum < 0) Rprintf("unreachable\n");
}

BENCH bench_class_names_gets(int count)
{
    SEXP x = PROTECT(allocVector(REALSXP, 2));
    SEXP class = PROTECT(mkString("rytest_class"));
    SEXP names = PROTECT(allocVector(STRSXP, 2));
    SET_STRING_ELT(names, 0, mkChar("a"));
    SET_STRING_ELT(names, 1, mkChar("b"));
    for (int i = 0; i < count; i++) {
        classgets(x, class);
        namesgets(x, names);
    }
    UNPROTECT(3);
}

BENCH bench_set_car_cdr(int count)
{
    SEXP x = PROTECT(ScalarInteger(1));
    SEXP cell = PROTECT(CONS(x, R_NilValue));
    for (int i = 0; i < count; i++) {
        SETCAR(cell, x);
        SETCDR(cell, R_NilValue);
    }
    UNPROTECT(2);
}

BENCH bench_binding_probes(int count)
{
    SEXP env = PROTECT(R_NewEnv(R_EmptyEnv, TRUE, 0));
    SEXP symbol = install("rytest.variable");
    defineVar(symbol, R_NilValue, env);
    int sum = 0;
    for (int i = 0; i < count; i++)
        sum += R_existsVarInFrame(env, symbol) + R_GetBindingType(symbol, env);
    UNPROTECT(1);
    if (sum < 0) Rprintf("unreachable\n");
}

/* `env` binds `lazy` with delayedAssign(), since the C API has no way to make a promise. */
BENCH bench_delayed_binding(int count, SEXP env)
{
    SEXP symbol = install("lazy");
    intptr_t sum = 0;
    for (int i = 0; i < count; i++)
        sum += (intptr_t) R_DelayedBindingExpression(symbol, env)
            + (intptr_t) R_DelayedBindingEnvironment(symbol, env);
    if (sum == 1) Rprintf("unreachable\n");
}

/* data.table's `alloc.col` over-allocates a column list and its names by 1024 slots and shrinks
   them to the table's columns. One pair grown and shrunk again keeps allocation out of the loop. */
BENCH bench_resizable_grow_shrink(int count)
{
    SEXP columns = PROTECT(R_allocResizableVector(VECSXP, 1027));
    SEXP names = PROTECT(R_allocResizableVector(STRSXP, 1027));
    for (int i = 0; i < count; i++) {
        R_resizeVector(columns, 3);
        R_resizeVector(names, 3);
        R_resizeVector(columns, 1027);
        R_resizeVector(names, 1027);
    }
    UNPROTECT(2);
}

/* rlang's `capture` copies each captured argument's expression, a small call like this one. */
BENCH bench_duplicate_call(int count)
{
    SEXP inner = PROTECT(lang3(install("g"), install("z"), ScalarInteger(1)));
    SEXP sum = PROTECT(lang3(install("+"), install("y"), inner));
    SEXP call = PROTECT(lang4(install("f"), install("x"), sum, mkString("a")));
    intptr_t total = 0;
    for (int i = 0; i < count; i++)
        total += (intptr_t) Rf_duplicate(call);
    UNPROTECT(3);
    if (total == 1) Rprintf("unreachable\n");
}

SEXP rytest_api_bench(SEXP count, SEXP env)
{
    int n = INTEGER(count)[0];
    /* A first install of a name can grow the symbol table, a one-time cost of hundreds of
       thousands of instructions that would land in whichever loop installs first. Installing
       the loops' names here keeps it out of every measured loop. */
    install("rytest.tag");
    install("rytest.symbol");
    install("rytest.f");
    install("rytest.variable");
    /* A collection before each loop keeps one from landing inside a measured loop. */
    R_gc();
    bench_set_attrib_symbol(n);
    R_gc();
    bench_set_attrib_class(n);
    R_gc();
    bench_set_attrib_dim(n);
    R_gc();
    bench_set_attrib_dimnames(n);
    R_gc();
    bench_set_attrib_names(n);
    R_gc();
    bench_get_attrib(n);
    R_gc();
    bench_alloc_vector(n);
    R_gc();
    bench_scalar_integer(n);
    R_gc();
    bench_scalar_logical(n);
    R_gc();
    bench_mk_string(n);
    R_gc();
    bench_install(n);
    R_gc();
    bench_nrows_ncols(n);
    R_gc();
    bench_lang2(n);
    R_gc();
    bench_cons(n);
    R_gc();
    bench_as_scalars(n);
    R_gc();
    bench_inherits(n);
    R_gc();
    bench_protect_with_index(n);
    R_gc();
    bench_char_is_ascii(n);
    R_gc();
    bench_external_ptr_addr(n);
    R_gc();
    bench_get_option(n);
    R_gc();
    bench_class_names_gets(n);
    R_gc();
    bench_set_car_cdr(n);
    R_gc();
    bench_binding_probes(n);
    R_gc();
    bench_delayed_binding(n, env);
    R_gc();
    bench_resizable_grow_shrink(n);
    R_gc();
    bench_duplicate_call(n);
    return R_NilValue;
}

/* Stores a newly allocated element at x[index]: an integer scalar holding `value` in a list, or
 * a string spelling it in a character vector. The element is young and only x holds it. */
SEXP rytest_set_young(SEXP x, SEXP index, SEXP value)
{
    int number = asInteger(value);
    if (TYPEOF(x) == STRSXP) {
        char text[32];
        snprintf(text, sizeof text, "young %d", number);
        SET_STRING_ELT(x, asInteger(index), mkChar(text));
    } else {
        SET_VECTOR_ELT(x, asInteger(index), ScalarInteger(number));
    }
    return R_NilValue;
}

/* Reverses the elements of the list or character vector x in place, through the element pointer
 * accessor `via` names, the way data.table's setcolorder permutes a table's columns: memcpy
 * through a pointer that may be declared read-only. No element is stored through
 * SET_VECTOR_ELT or SET_STRING_ELT. */
SEXP rytest_reverse_handles(SEXP x, SEXP via)
{
    int string = TYPEOF(x) == STRSXP;
    SEXP *elements;
    switch (asInteger(via)) {
    case 0: elements = (SEXP *) DATAPTR_RO(x); break;
    case 1: elements = (SEXP *) (DATAPTR_RO)(x); break;
    case 2: elements = (SEXP *) (string ? STRING_PTR_RO(x) : VECTOR_PTR_RO(x)); break;
    case 3: elements = (SEXP *) DATAPTR_OR_NULL(x); break;
    case 4: elements = (SEXP *) DATAPTR(x); break;
    default: elements = string ? STRING_PTR(x) : (SEXP *) VECTOR_PTR(x); break;
    }
    if (elements == NULL)
        error("no element pointer");
    R_xlen_t n = XLENGTH(x);
    SEXP *reversed = (SEXP *) R_alloc(n, sizeof(SEXP));
    for (R_xlen_t i = 0; i < n; i++)
        reversed[i] = elements[n - 1 - i];
    memcpy(elements, reversed, n * sizeof(SEXP));
    return R_NilValue;
}

SEXP rytest_cpp_unwind(SEXP call);
SEXP rytest_destructor_count(void);

static const R_CallMethodDef call_entries[] = {
    {"rytest_sum", (DL_FUNC) &rytest_sum, 1},
    {"rytest_types", (DL_FUNC) &rytest_types, 1},
    {"rytest_maphash_fill", (DL_FUNC) &rytest_maphash_fill, 0},
    {"rytest_maphash", (DL_FUNC) &rytest_maphash, 0},
    {"rytest_make_list", (DL_FUNC) &rytest_make_list, 1},
    {"rytest_gc_churn", (DL_FUNC) &rytest_gc_churn, 1},
    {"rytest_unprotected_temporaries", (DL_FUNC) &rytest_unprotected_temporaries, 1},
    {"rytest_protect_leak", (DL_FUNC) &rytest_protect_leak, 0},
    {"rytest_unprotect_too_many", (DL_FUNC) &rytest_unprotect_too_many, 0},
    {"rytest_protect_overflow", (DL_FUNC) &rytest_protect_overflow, 0},
    {"rytest_protect_depth_error", (DL_FUNC) &rytest_protect_depth_error, 0},
    {"rytest_error", (DL_FUNC) &rytest_error, 1},
    {"rytest_errorcall", (DL_FUNC) &rytest_errorcall, 0},
    {"rytest_warning", (DL_FUNC) &rytest_warning, 0},
    {"rytest_eval", (DL_FUNC) &rytest_eval, 2},
    {"rytest_try_eval", (DL_FUNC) &rytest_try_eval, 1},
    {"rytest_lcons_call", (DL_FUNC) &rytest_lcons_call, 2},
    {"rytest_unwind_protect", (DL_FUNC) &rytest_unwind_protect, 1},
    {"rytest_cleanup_state", (DL_FUNC) &rytest_cleanup_state, 0},
    {"rytest_toplevel", (DL_FUNC) &rytest_toplevel, 1},
    {"rytest_try_catch", (DL_FUNC) &rytest_try_catch, 1},
    {"rytest_calling_error_handler", (DL_FUNC) &rytest_calling_error_handler, 2},
    {"rytest_exec_with_cleanup", (DL_FUNC) &rytest_exec_with_cleanup, 1},
    {"rytest_r_alloc", (DL_FUNC) &rytest_r_alloc, 1},
    {"rytest_r_alloc_error", (DL_FUNC) &rytest_r_alloc_error, 1},
    {"rytest_external_ptr", (DL_FUNC) &rytest_external_ptr, 1},
    {"rytest_external_value", (DL_FUNC) &rytest_external_value, 1},
    {"rytest_finalized", (DL_FUNC) &rytest_finalized, 0},
    {"rytest_dropped_temporary", (DL_FUNC) &rytest_dropped_temporary, 2},
    {"rytest_sequence", (DL_FUNC) &rytest_sequence, 2},
    {"rytest_sequence_info", (DL_FUNC) &rytest_sequence_info, 1},
    {"rytest_call_callable", (DL_FUNC) &rytest_call_callable, 1},
    {"rytest_missing_callable", (DL_FUNC) &rytest_missing_callable, 0},
    {"rytest_strings", (DL_FUNC) &rytest_strings, 0},
    {"rytest_embedded_nul", (DL_FUNC) &rytest_embedded_nul, 0},
    {"rytest_coerce", (DL_FUNC) &rytest_coerce, 2},
    {"rytest_matrix", (DL_FUNC) &rytest_matrix, 2},
    {"rytest_extents", (DL_FUNC) &rytest_extents, 1},
    {"rytest_environment", (DL_FUNC) &rytest_environment, 0},
    {"rytest_get_var", (DL_FUNC) &rytest_get_var, 0},
    {"rytest_get_var_unbound", (DL_FUNC) &rytest_get_var_unbound, 0},
    {"rytest_null_eval", (DL_FUNC) &rytest_null_eval, 0},
    {"rytest_null_try_eval", (DL_FUNC) &rytest_null_try_eval, 0},
    {"rytest_null_new_object", (DL_FUNC) &rytest_null_new_object, 0},
    {"rytest_duplicate", (DL_FUNC) &rytest_duplicate, 1},
    {"rytest_identical", (DL_FUNC) &rytest_identical, 2},
    {"rytest_unif", (DL_FUNC) &rytest_unif, 1},
    {"rytest_sample", (DL_FUNC) &rytest_sample, 2},
    {"rytest_cpp_unwind", (DL_FUNC) &rytest_cpp_unwind, 1},
    {"rytest_try_catch_failing_handler", (DL_FUNC) &rytest_try_catch_failing_handler, 1},
    {"rytest_escaped_temporary", (DL_FUNC) &rytest_escaped_temporary, 0},
    {"rytest_return_null", (DL_FUNC) &rytest_return_null, 0},
    {"rytest_setcdr_any", (DL_FUNC) &rytest_setcdr_any, 0},
    {"rytest_remove_dim", (DL_FUNC) &rytest_remove_dim, 0},
    {"rytest_dimnames_filled_late", (DL_FUNC) &rytest_dimnames_filled_late, 0},
    {"rytest_check_class_table", (DL_FUNC) &rytest_check_class_table, 0},
    {"rytest_named_dim", (DL_FUNC) &rytest_named_dim, 0},
    {"rytest_dim_keeps_names", (DL_FUNC) &rytest_dim_keeps_names, 0},
    {"rytest_trim_in_place", (DL_FUNC) &rytest_trim_in_place, 1},
    {"rytest_destructor_count", (DL_FUNC) &rytest_destructor_count, 0},
    {"rytest_api_extras", (DL_FUNC) &rytest_api_extras, 0},
    {"rytest_accessor_agreement", (DL_FUNC) &rytest_accessor_agreement, 1},
    {"rytest_reverse_handles", (DL_FUNC) &rytest_reverse_handles, 2},
    {"rytest_set_young", (DL_FUNC) &rytest_set_young, 3},
    {"rytest_frame_lifetime", (DL_FUNC) &rytest_frame_lifetime, 1},
    {"rytest_interrupt", (DL_FUNC) &rytest_interrupt, 0},
    {"rytest_suspended_interrupt", (DL_FUNC) &rytest_suspended_interrupt, 0},
    {"rytest_suspended_progress", (DL_FUNC) &rytest_suspended_progress, 0},
    {"rytest_suspended_error", (DL_FUNC) &rytest_suspended_error, 0},
    {"rytest_closure_lookup", (DL_FUNC) &rytest_closure_lookup, 2},
    {"rytest_keep_callback", (DL_FUNC) &rytest_keep_callback, 1},
    {"rytest_run_callback", (DL_FUNC) &rytest_run_callback, 0},
    {"rytest_keep_promise", (DL_FUNC) &rytest_keep_promise, 2},
    {"rytest_force_promise", (DL_FUNC) &rytest_force_promise, 0},
    {"rytest_promise_fields", (DL_FUNC) &rytest_promise_fields, 2},
    {"rytest_env_accessor", (DL_FUNC) &rytest_env_accessor, 3},
    {"rytest_api_op", (DL_FUNC) &rytest_api_op, 4},
    {"rytest_api_bench", (DL_FUNC) &rytest_api_bench, 2},
    {NULL, NULL, 0}
};

void R_init_rytest(DllInfo *dll)
{
    R_registerRoutines(dll, NULL, call_entries, NULL, NULL);
    R_useDynamicSymbols(dll, FALSE);
    R_RegisterCCallable("rytest", "twice", (DL_FUNC) twice);

    sequence_class = R_make_altinteger_class("sequence", "rytest", dll);
    R_set_altrep_Length_method(sequence_class, sequence_length);
    R_set_altinteger_Elt_method(sequence_class, sequence_elt);
    R_set_altvec_Dataptr_method(sequence_class, sequence_dataptr);
    R_set_altvec_Dataptr_or_null_method(sequence_class, sequence_dataptr_or_null);
    R_set_altinteger_Is_sorted_method(sequence_class, sequence_is_sorted);
}
