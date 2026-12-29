/* Test extension exercising RFC 003 M3 PG 18 ABI:
 * - Per-call MemoryContext arena (palloc0, repalloc, intentional non-pfree verified by ASan)
 * - Overflow-checked array allocation (pgarbor_palloc_array)
 * - varlena / text helpers (SET_VARSIZE, VARSIZE_ANY_EXHDR, VARDATA_ANY,
 *   cstring_to_text, cstring_to_text_with_len, text_to_cstring, PG_RETURN_TEXT_P)
 * - PG_TRY / PG_CATCH / PG_END_TRY / PG_RE_THROW / ereport(ERROR, ...)
 * - DefineCustomStringVariable GUC registration in _PG_init
 */
#include "../pg18_abi.h"

#include <stdio.h>
#include <string.h>

PG_MODULE_MAGIC;

static char *g_greeting = NULL;
static char *g_suset_var = NULL;
static char *g_postmaster_var = NULL;
static char *g_checked_var = NULL;

static bool check_abi_guc(char **newval, void **extra, int source) {
    (void)extra;
    (void)source;
    if (newval == NULL || *newval == NULL) {
        return false;
    }
    if (strcmp(*newval, "bad") == 0) {
        return false;
    }
    if (strcmp(*newval, "throw") == 0) {
        ereport(ERROR, (errcode(ERRCODE_INVALID_PARAMETER_VALUE), errmsg("check_hook boom")));
    }
    if (strcmp(*newval, "norm") == 0) {
        /* Replace with palloc'd string to prove host never free()s palloc pointers. */
        *newval = pstrdup("normalized");
    }
    return true;
}

static void assign_abi_guc(const char *newval, void *extra) {
    (void)extra;
    if (newval != NULL && strcmp(newval, "assign_throw") == 0) {
        ereport(ERROR, (errcode(ERRCODE_INTERNAL_ERROR), errmsg("assign_hook boom")));
    }
}

PG_EXPORT void _PG_init(void) {
    DefineCustomStringVariable(
        "abi_v18.greeting",
        "Greeting prefix used by abi_v18_ext.",
        NULL,
        &g_greeting,
        "hello",
        PGC_USERSET,
        0,
        NULL,
        NULL,
        NULL
    );
    DefineCustomStringVariable(
        "abi_v18.suset_var",
        "Superuser-only test GUC.",
        NULL,
        &g_suset_var,
        "secret",
        PGC_SUSET,
        0,
        NULL,
        NULL,
        NULL
    );
    DefineCustomStringVariable(
        "abi_v18.postmaster_var",
        "Postmaster-only test GUC.",
        NULL,
        &g_postmaster_var,
        "fixed",
        PGC_POSTMASTER,
        0,
        NULL,
        NULL,
        NULL
    );
    DefineCustomStringVariable(
        "abi_v18.checked_var",
        "Checked test GUC.",
        NULL,
        &g_checked_var,
        "ok",
        PGC_USERSET,
        0,
        check_abi_guc,
        assign_abi_guc,
        NULL
    );
}

PG_FUNCTION_INFO_V1(read_guc);
PG_EXPORT Datum read_guc(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_greeting != NULL ? g_greeting : "");
}

PG_FUNCTION_INFO_V1(read_checked_guc);
PG_EXPORT Datum read_checked_guc(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_checked_var != NULL ? g_checked_var : "");
}

PG_FUNCTION_INFO_V1(arena_text_roundtrip);
PG_EXPORT Datum arena_text_roundtrip(PG_FUNCTION_ARGS) {
    if (PG_NARGS() != 1 || PG_ARGISNULL(0)) {
        PG_RETURN_NULL();
    }
    /* Exercise PG_GETARG_TEXT_PP -> text_to_cstring -> palloc0/repalloc -> text helpers. */
    text *in_text = PG_GETARG_TEXT_PP(0);
    char *in_cstr = text_to_cstring(in_text);
    const char *prefix = (g_greeting != NULL) ? g_greeting : "";
    size_t prefix_len = strlen(prefix);
    size_t in_len = strlen(in_cstr);
    size_t total_len = prefix_len + 1 + in_len;

    /* Deliberately start small with palloc0 and grow with repalloc; omit pfree so
     * ASan/LSan confirms the host's per-call arena frees every allocation. */
    char *buf = (char *)palloc0(4);
    buf = (char *)repalloc(buf, total_len + 1);
    memcpy(buf, prefix, prefix_len);
    buf[prefix_len] = ':';
    memcpy(buf + prefix_len + 1, in_cstr, in_len);
    buf[total_len] = '\0';

    /* Build varlena text directly via SET_VARSIZE and verify with VARSIZE_ANY_EXHDR/VARDATA_ANY. */
    text *manual = (text *)palloc((size_t)VARHDRSZ + total_len);
    SET_VARSIZE(manual, (size_t)VARHDRSZ + total_len);
    memcpy(VARDATA(manual), buf, total_len);
    if (VARSIZE_ANY_EXHDR(manual) != total_len ||
        memcmp(VARDATA_ANY(manual), buf, total_len) != 0) {
        ereport(ERROR, (errcode(ERRCODE_INTERNAL_ERROR), errmsg("varlena roundtrip mismatch")));
    }

    /* Also exercise cstring_to_text_with_len for the returned value. */
    text *out = cstring_to_text_with_len(VARDATA_ANY(manual), (int)VARSIZE_ANY_EXHDR(manual));
    PG_RETURN_TEXT_P(out);
}

PG_FUNCTION_INFO_V1(try_catch_recover);
PG_EXPORT Datum try_catch_recover(PG_FUNCTION_ARGS) {
    const char *msg = (PG_NARGS() >= 1 && !PG_ARGISNULL(0)) ? PG_GETARG_CSTRING(0) : "none";
    bool volatile caught = false;

    /* Allocate before throwing; per-call arena must clean it up after recovery. */
    char *scratch = (char *)palloc0(64);
    (void)scratch;

    PG_TRY();
    {
        ereport(
            ERROR,
            (errcode(ERRCODE_INVALID_PARAMETER_VALUE), errmsg("caught:%s", msg))
        );
    }
    PG_CATCH();
    {
        const ErrorData *ed = pgarbor_current_error_data();
        if (ed != NULL && ed->sqlerrcode == ERRCODE_INVALID_PARAMETER_VALUE) {
            caught = true;
        }
        FlushErrorState();
    }
    PG_END_TRY();

    if (!caught) {
        ereport(ERROR, (errcode(ERRCODE_INTERNAL_ERROR), errmsg("expected caught error")));
    }
    size_t n = strlen("recovered:") + strlen(msg) + 1;
    char *out = (char *)palloc(n);
    snprintf(out, n, "recovered:%s", msg);
    PG_RETURN_CSTRING(out);
}

PG_FUNCTION_INFO_V1(rethrow_error);
PG_EXPORT Datum rethrow_error(PG_FUNCTION_ARGS) {
    const char *msg = (PG_NARGS() >= 1 && !PG_ARGISNULL(0)) ? PG_GETARG_CSTRING(0) : "inner";
    PG_TRY();
    {
        ereport(ERROR, (errcode(ERRCODE_DATA_EXCEPTION), errmsg("rethrow:%s", msg)));
    }
    PG_CATCH();
    {
        PG_RE_THROW();
    }
    PG_END_TRY();
    PG_RETURN_NULL();
}

PG_FUNCTION_INFO_V1(uncaught_error);
PG_EXPORT Datum uncaught_error(PG_FUNCTION_ARGS) {
    const char *msg = (PG_NARGS() >= 1 && !PG_ARGISNULL(0)) ? PG_GETARG_CSTRING(0) : "kaboom";
    /* Leak a scratch buffer before raising ERROR to verify arena cleanup on error path. */
    char *leaked = (char *)palloc0(128);
    (void)leaked;
    ereport(
        ERROR,
        (errcode(ERRCODE_DATA_EXCEPTION),
         errmsg("boom:%s", msg),
         errdetail("detail text"),
         errhint("hint text"))
    );
    PG_RETURN_NULL();
}

PG_FUNCTION_INFO_V1(alloc_overflow);
PG_EXPORT Datum alloc_overflow(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    bool volatile caught = false;

    PG_TRY();
    {
        void *p = pgarbor_palloc_array((SIZE_MAX / 2) + 1, 4);
        (void)p;
    }
    PG_CATCH();
    {
        const ErrorData *ed = pgarbor_current_error_data();
        if (ed != NULL && ed->sqlerrcode == ERRCODE_OUT_OF_MEMORY) {
            caught = true;
        }
        FlushErrorState();
    }
    PG_END_TRY();

    if (!caught) {
        ereport(ERROR, (errcode(ERRCODE_INTERNAL_ERROR), errmsg("overflow was not caught")));
    }
    PG_RETURN_CSTRING(pstrdup("overflow_caught"));
}

PG_FUNCTION_INFO_V1(nested_error_stack_rethrow);
PG_EXPORT Datum nested_error_stack_rethrow(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_TRY();
    {
        ereport(
            ERROR,
            (errcode(ERRCODE_DATA_EXCEPTION),
             errmsg("outer:original"),
             errdetail("outer detail"),
             errhint("outer hint"))
        );
    }
    PG_CATCH();
    {
        /* Emitting NOTICE/WARNING inside PG_CATCH must not wipe the outer error. */
        ereport(NOTICE, (errmsg("notice inside catch")));
        ereport(WARNING, (errmsg("warning inside catch")));
        PG_RE_THROW();
    }
    PG_END_TRY();
    PG_RETURN_NULL();
}

PG_FUNCTION_INFO_V1(return_text_with_nul);
PG_EXPORT Datum return_text_with_nul(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    const char payload[5] = { 'a', 'b', '\0', 'c', 'd' };
    text *t = (text *)palloc((size_t)VARHDRSZ + sizeof(payload));
    SET_VARSIZE(t, (size_t)VARHDRSZ + sizeof(payload));
    memcpy(VARDATA(t), payload, sizeof(payload));
    PG_RETURN_TEXT_P(t);
}

PG_FUNCTION_INFO_V1(parse_int32_arg);
PG_EXPORT Datum parse_int32_arg(PG_FUNCTION_ARGS) {
    PG_RETURN_INT32(PG_GETARG_INT32(0));
}

PG_FUNCTION_INFO_V1(parse_int64_arg);
PG_EXPORT Datum parse_int64_arg(PG_FUNCTION_ARGS) {
    PG_RETURN_INT64(PG_GETARG_INT64(0));
}
