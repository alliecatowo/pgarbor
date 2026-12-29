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
}

PG_FUNCTION_INFO_V1(read_guc);
PG_EXPORT Datum read_guc(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_greeting != NULL ? g_greeting : "");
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
