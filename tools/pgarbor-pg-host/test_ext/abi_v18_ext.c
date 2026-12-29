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
static char *g_realloc_trigger = NULL;
static char *g_dyn_check_vars[32];
static char g_dyn_check_names[32][32];
static char *g_dyn_assign_vars[32];
static char g_dyn_assign_names[32][32];
static const char *g_last_assigned = NULL;
static const char *g_cached_greeting_ptr = NULL;

static void register_dyn_gucs(const char *prefix, char names[32][32], char *vars[32]) {
    for (int i = 0; i < 32; i++) {
        snprintf(names[i], 32, "abi_v18.%s_%02d", prefix, i);
        DefineCustomStringVariable(
            names[i],
            "Dynamic GUC forcing g_gucs reallocation.",
            NULL,
            &vars[i],
            "dyn_init",
            PGC_USERSET,
            0,
            NULL,
            NULL,
            NULL
        );
    }
}

static bool check_realloc_trigger(char **newval, void **extra, int source) {
    (void)extra;
    (void)source;
    if (newval == NULL || *newval == NULL) {
        return false;
    }
    if (strcmp(*newval, "trigger_check") == 0) {
        register_dyn_gucs("dyn_c", g_dyn_check_names, g_dyn_check_vars);
    }
    return true;
}

static void assign_realloc_trigger(const char *newval, void *extra) {
    (void)extra;
    if (newval != NULL && strcmp(newval, "trigger_assign") == 0) {
        register_dyn_gucs("dyn_a", g_dyn_assign_names, g_dyn_assign_vars);
    }
}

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
    /* Intentionally cache newval to prove host retires (not frees) GUC strings. */
    g_last_assigned = newval;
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
    DefineCustomStringVariable(
        "abi_v18.realloc_trigger",
        "Realloc-triggering test GUC.",
        NULL,
        &g_realloc_trigger,
        "init",
        PGC_USERSET,
        0,
        check_realloc_trigger,
        assign_realloc_trigger,
        NULL
    );
}

PG_FUNCTION_INFO_V1(read_guc);
PG_EXPORT Datum read_guc(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_greeting != NULL ? g_greeting : "");
}

PG_FUNCTION_INFO_V1(cache_greeting_ptr);
PG_EXPORT Datum cache_greeting_ptr(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    g_cached_greeting_ptr = g_greeting;
    PG_RETURN_CSTRING(g_cached_greeting_ptr != NULL ? g_cached_greeting_ptr : "");
}

PG_FUNCTION_INFO_V1(read_cached_greeting_ptr);
PG_EXPORT Datum read_cached_greeting_ptr(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_cached_greeting_ptr != NULL ? g_cached_greeting_ptr : "");
}

PG_FUNCTION_INFO_V1(read_suset_guc);
PG_EXPORT Datum read_suset_guc(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_suset_var != NULL ? g_suset_var : "");
}

PG_FUNCTION_INFO_V1(read_last_assigned);
PG_EXPORT Datum read_last_assigned(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_last_assigned != NULL ? g_last_assigned : "");
}

PG_FUNCTION_INFO_V1(read_checked_guc);
PG_EXPORT Datum read_checked_guc(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_checked_var != NULL ? g_checked_var : "");
}

PG_FUNCTION_INFO_V1(read_realloc_trigger);
PG_EXPORT Datum read_realloc_trigger(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING(g_realloc_trigger != NULL ? g_realloc_trigger : "");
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

PG_FUNCTION_INFO_V1(return_oversized_text);
PG_EXPORT Datum return_oversized_text(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    /* Raw length fits inside 16 MiB, but JSON wrapper pushes total frame over limit. */
    size_t len = (16u * 1024u * 1024u) - 16u;
    text *t = (text *)palloc((size_t)VARHDRSZ + len);
    SET_VARSIZE(t, (size_t)VARHDRSZ + len);
    memset(VARDATA(t), 'a', len);
    PG_RETURN_TEXT_P(t);
}

PG_FUNCTION_INFO_V1(return_oversized_escaped_text);
PG_EXPORT Datum return_oversized_escaped_text(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    /* Raw length is ~8 MiB, but JSON escaping ('\n' -> "\\n") pushes frame over 16 MiB. */
    size_t len = (8u * 1024u * 1024u) + 16u;
    text *t = (text *)palloc((size_t)VARHDRSZ + len);
    SET_VARSIZE(t, (size_t)VARHDRSZ + len);
    memset(VARDATA(t), '\n', len);
    PG_RETURN_TEXT_P(t);
}

PG_FUNCTION_INFO_V1(return_oversized_cstring);
PG_EXPORT Datum return_oversized_cstring(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    size_t len = (16u * 1024u * 1024u) - 16u;
    char *s = (char *)palloc(len + 1u);
    memset(s, 'b', len);
    s[len] = '\0';
    PG_RETURN_CSTRING(s);
}

PG_FUNCTION_INFO_V1(return_invalid_utf8_cstring);
PG_EXPORT Datum return_invalid_utf8_cstring(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    PG_RETURN_CSTRING("\xff\xfe");
}

PG_FUNCTION_INFO_V1(six_caught_errors);
PG_EXPORT Datum six_caught_errors(PG_FUNCTION_ARGS) {
    (void)fcinfo;
    int volatile caught = 0;
    for (int volatile i = 0; i < 6; i++) {
        PG_TRY();
        {
            ereport(
                ERROR,
                (errcode(ERRCODE_DATA_EXCEPTION), errmsg("caught error %d", i))
            );
        }
        PG_CATCH();
        {
            /* Intentionally omit FlushErrorState() to verify PG_END_TRY unwinding. */
            caught++;
        }
        PG_END_TRY();
    }
    if (caught != 6) {
        ereport(ERROR, (errcode(ERRCODE_INTERNAL_ERROR), errmsg("expected 6 caught errors")));
    }
    PG_RETURN_CSTRING("six_ok");
}

PG_FUNCTION_INFO_V1(spi_roundtrip_abi);
PG_EXPORT Datum spi_roundtrip_abi(PG_FUNCTION_ARGS) {
    const char *sql = (PG_NARGS() >= 1 && !PG_ARGISNULL(0)) ? PG_GETARG_CSTRING(0) : "SELECT 1";
    char *val = NULL;
    char *err = NULL;
    int rc = pgarbor_spi_execute(sql, true, 1, &val, &err);
    char *out = NULL;
    if (rc != 0) {
        size_t n = strlen("SPI_ERR:") + (err != NULL ? strlen(err) : 7) + 1;
        out = (char *)palloc(n);
        snprintf(out, n, "SPI_ERR:%s", err != NULL ? err : "unknown");
    } else {
        size_t n = strlen("SPI_OK:") + (val != NULL ? strlen(val) : 4) + 1;
        out = (char *)palloc(n);
        snprintf(out, n, "SPI_OK:%s", val != NULL ? val : "NULL");
    }
    free(val);
    free(err);
    PG_RETURN_CSTRING(out);
}
