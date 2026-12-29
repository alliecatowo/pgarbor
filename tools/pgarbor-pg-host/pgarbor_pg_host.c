/*
 * pgarbor-pg-host: out-of-process C11 POSIX host worker for RFC 003 Milestone 2.
 *
 * Protocol: length-framed JSON over a Unix domain socket:
 *   [len: u32 LE][utf8 JSON payload of len bytes]
 * Rejects frames with len == 0 or len > 16 MiB before allocating.
 *
 * Usage: pgarbor-pg-host --socket <unix_path>
 */
#define _POSIX_C_SOURCE 200809L

#include "pg18_abi.h"

#include <dlfcn.h>
#include <errno.h>
#include <inttypes.h>
#include <limits.h>
#include <signal.h>
#include <stdarg.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

#define MAX_FRAME_BYTES (16u * 1024u * 1024u)
#define MAX_JSON_DEPTH 32

/* -------------------------------------------------------------------------- */
/* Exported hook globals and fail-closed registration state                   */
/* -------------------------------------------------------------------------- */

PG_EXPORT void *ExecutorStart_hook = NULL;
PG_EXPORT void *ExecutorRun_hook = NULL;
PG_EXPORT void *planner_hook = NULL;
PG_EXPORT void *ProcessUtility_hook = NULL;

static char **g_bgworkers = NULL;
static size_t g_bgworkers_len = 0;
static size_t g_bgworkers_cap = 0;
static uint64_t g_shmem_bytes = 0;

static int g_sock_fd = -1;
static bool g_in_call = false;
static bool g_protocol_error = false;
static uint64_t g_active_frame_id = 0;
static uint64_t g_next_call_id = 1;

typedef struct LoadedLib {
    char *requested_path;
    char *resolved_path;
    void *handle;
    Pg_magic_struct magic;
} LoadedLib;

static LoadedLib *g_libs = NULL;
static size_t g_libs_len = 0;
static size_t g_libs_cap = 0;

static char *xstrdup(const char *s) {
    if (s == NULL) {
        return NULL;
    }
    size_t n = strlen(s);
    char *copy = (char *)malloc(n + 1);
    if (copy == NULL) {
        return NULL;
    }
    memcpy(copy, s, n + 1);
    return copy;
}

/* -------------------------------------------------------------------------- */
/* Error reporting & PG_TRY / PG_CATCH runtime                                */
/* -------------------------------------------------------------------------- */

#define ERRORDATA_STACK_SIZE 5

PG_EXPORT sigjmp_buf *PG_exception_stack = NULL;
static ErrorData g_err_stack[ERRORDATA_STACK_SIZE];
static int g_err_depth = -1;

static bool send_notice(
    uint64_t frame_id,
    const char *sqlstate,
    const char *message,
    const char *detail,
    const char *hint
);

static void decode_sqlstate(int code, char out[6]) {
    if (code == 0) {
        memcpy(out, "XX000", 6);
        return;
    }
    out[0] = (char)PGUNSIXBIT(code);
    out[1] = (char)PGUNSIXBIT(code >> 6);
    out[2] = (char)PGUNSIXBIT(code >> 12);
    out[3] = (char)PGUNSIXBIT(code >> 18);
    out[4] = (char)PGUNSIXBIT(code >> 24);
    out[5] = '\0';
}

static ErrorData *current_err_slot(void) {
    if (g_err_depth < 0 || g_err_depth >= ERRORDATA_STACK_SIZE) {
        return NULL;
    }
    return &g_err_stack[g_err_depth];
}

static void pop_error_state(void) {
    if (g_err_depth >= 0) {
        memset(&g_err_stack[g_err_depth], 0, sizeof(g_err_stack[g_err_depth]));
        g_err_depth--;
    }
}

PG_EXPORT void pgarbor_err_start(int elevel, const char *filename, int lineno, const char *funcname) {
    (void)filename;
    (void)lineno;
    (void)funcname;
    if (g_err_depth + 1 >= ERRORDATA_STACK_SIZE) {
        fprintf(stderr, "pgarbor-pg-host: error stack overflow (depth=%d)\n", g_err_depth + 1);
        abort();
    }
    g_err_depth++;
    ErrorData *ed = &g_err_stack[g_err_depth];
    memset(ed, 0, sizeof(*ed));
    ed->elevel = elevel;
    ed->sqlerrcode = 0;
}

PG_EXPORT int errcode(int sqlerrcode) {
    ErrorData *ed = current_err_slot();
    if (ed != NULL) {
        ed->sqlerrcode = sqlerrcode;
    }
    return 0;
}

PG_EXPORT int errmsg(const char *fmt, ...) {
    ErrorData *ed = current_err_slot();
    if (ed == NULL) {
        return 0;
    }
    if (fmt == NULL) {
        ed->message[0] = '\0';
        return 0;
    }
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(ed->message, sizeof(ed->message), fmt, ap);
    va_end(ap);
    return 0;
}

PG_EXPORT int errdetail(const char *fmt, ...) {
    ErrorData *ed = current_err_slot();
    if (ed == NULL) {
        return 0;
    }
    if (fmt == NULL) {
        ed->detail[0] = '\0';
        ed->has_detail = false;
        return 0;
    }
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(ed->detail, sizeof(ed->detail), fmt, ap);
    va_end(ap);
    ed->has_detail = true;
    return 0;
}

PG_EXPORT int errhint(const char *fmt, ...) {
    ErrorData *ed = current_err_slot();
    if (ed == NULL) {
        return 0;
    }
    if (fmt == NULL) {
        ed->hint[0] = '\0';
        ed->has_hint = false;
        return 0;
    }
    va_list ap;
    va_start(ap, fmt);
    vsnprintf(ed->hint, sizeof(ed->hint), fmt, ap);
    va_end(ap);
    ed->has_hint = true;
    return 0;
}

PG_EXPORT const ErrorData *pgarbor_current_error_data(void) {
    return current_err_slot();
}

PG_EXPORT ErrorData *CopyErrorData(void) {
    ErrorData *ed = current_err_slot();
    ErrorData *copy = (ErrorData *)palloc0(sizeof(ErrorData));
    if (ed != NULL) {
        memcpy(copy, ed, sizeof(ErrorData));
    }
    return copy;
}

PG_EXPORT void FlushErrorState(void) {
    memset(g_err_stack, 0, sizeof(g_err_stack));
    g_err_depth = -1;
}

PG_EXPORT int pgarbor_err_depth(void) {
    return g_err_depth;
}

PG_EXPORT void pgarbor_err_unwind(int depth) {
    while (g_err_depth > depth && g_err_depth >= 0) {
        pop_error_state();
    }
}

PG_EXPORT void pgarbor_re_throw(void) {
    ErrorData *ed = current_err_slot();
    if (ed == NULL) {
        fprintf(stderr, "pgarbor-pg-host: PG_RE_THROW with empty error stack\n");
        abort();
    }
    if (PG_exception_stack != NULL) {
        siglongjmp(*PG_exception_stack, 1);
    }
    fprintf(stderr, "pgarbor-pg-host: PG_RE_THROW without active PG_TRY: %s\n", ed->message);
    abort();
}

PG_EXPORT void pgarbor_err_finish(void) {
    ErrorData *ed = current_err_slot();
    if (ed == NULL) {
        return;
    }
    int elevel = ed->elevel;
    if (elevel < ERROR) {
        if (g_in_call && g_sock_fd >= 0 && elevel >= INFO) {
            char sqlstate[6];
            decode_sqlstate(ed->sqlerrcode, sqlstate);
            if (ed->sqlerrcode == 0) {
                memcpy(sqlstate, elevel == WARNING ? "01000" : "00000", 6);
            }
            (void)send_notice(
                g_active_frame_id,
                sqlstate,
                ed->message,
                ed->has_detail ? ed->detail : NULL,
                ed->has_hint ? ed->hint : NULL
            );
        }
        pop_error_state();
        return;
    }
    if (ed->sqlerrcode == 0) {
        ed->sqlerrcode = ERRCODE_INTERNAL_ERROR;
    }
    if (ed->message[0] == '\0') {
        snprintf(ed->message, sizeof(ed->message), "extension raised error");
    }
    if (PG_exception_stack != NULL) {
        siglongjmp(*PG_exception_stack, 1);
    }
    fprintf(stderr, "pgarbor-pg-host: uncaught error (elevel=%d): %s\n", elevel, ed->message);
    abort();
}

/* -------------------------------------------------------------------------- */
/* Per-call tracked MemoryContext arena                                       */
/* -------------------------------------------------------------------------- */

#define PGARBOR_ALLOC_MAGIC_LIVE  UINT64_C(0x50474152424F5231)
#define PGARBOR_ALLOC_MAGIC_FREED UINT64_C(0x50474152424F5200)

typedef struct PgarborAllocHeader {
    uint64_t magic;
    struct PgarborAllocHeader *prev;
    struct PgarborAllocHeader *next;
    MemoryContext ctx;
    size_t size;
} PgarborAllocHeader;

struct MemoryContextData {
    PgarborAllocHeader *head;
    const char *name;
};

#define PGARBOR_ALIGN_MAX (_Alignof(max_align_t))
#define PGARBOR_ALLOC_HDR_SIZE \
    (((sizeof(PgarborAllocHeader) + PGARBOR_ALIGN_MAX - 1) / PGARBOR_ALIGN_MAX) * PGARBOR_ALIGN_MAX)

static struct MemoryContextData g_top_memory_context = { NULL, "TopMemoryContext" };
PG_EXPORT MemoryContext TopMemoryContext = &g_top_memory_context;
PG_EXPORT MemoryContext CurrentMemoryContext = &g_top_memory_context;

static void mcxt_link(MemoryContext ctx, PgarborAllocHeader *hdr) {
    hdr->ctx = ctx;
    hdr->prev = NULL;
    hdr->next = ctx->head;
    if (ctx->head != NULL) {
        ctx->head->prev = hdr;
    }
    ctx->head = hdr;
}

static void mcxt_unlink(PgarborAllocHeader *hdr) {
    if (hdr->prev != NULL) {
        hdr->prev->next = hdr->next;
    } else if (hdr->ctx != NULL && hdr->ctx->head == hdr) {
        hdr->ctx->head = hdr->next;
    }
    if (hdr->next != NULL) {
        hdr->next->prev = hdr->prev;
    }
    hdr->prev = NULL;
    hdr->next = NULL;
}

static void pgarbor_mcxt_reset(MemoryContext ctx) {
    if (ctx == NULL) {
        return;
    }
    PgarborAllocHeader *cur = ctx->head;
    ctx->head = NULL;
    while (cur != NULL) {
        PgarborAllocHeader *next = cur->next;
        cur->magic = PGARBOR_ALLOC_MAGIC_FREED;
        cur->ctx = NULL;
        free(cur);
        cur = next;
    }
}

static void mcxt_adopt(MemoryContext dst, MemoryContext src) {
    if (dst == NULL || src == NULL || src == dst) {
        return;
    }
    PgarborAllocHeader *cur = src->head;
    src->head = NULL;
    while (cur != NULL) {
        PgarborAllocHeader *next = cur->next;
        mcxt_link(dst, cur);
        cur = next;
    }
}

static void *mcxt_alloc_impl(MemoryContext ctx, size_t size, bool zero) {
    if (ctx == NULL) {
        ctx = TopMemoryContext;
    }
    if (size > MaxAllocSize || size > SIZE_MAX - PGARBOR_ALLOC_HDR_SIZE) {
        ereport(
            ERROR,
            (errcode(ERRCODE_OUT_OF_MEMORY),
             errmsg("invalid memory alloc request size %zu", size))
        );
    }
    size_t total = PGARBOR_ALLOC_HDR_SIZE + size;
    PgarborAllocHeader *hdr = zero
        ? (PgarborAllocHeader *)calloc(1, total)
        : (PgarborAllocHeader *)malloc(total);
    if (hdr == NULL) {
        ereport(
            ERROR,
            (errcode(ERRCODE_OUT_OF_MEMORY), errmsg("out of memory"))
        );
    }
    hdr->magic = PGARBOR_ALLOC_MAGIC_LIVE;
    hdr->size = size;
    mcxt_link(ctx, hdr);
    return (unsigned char *)hdr + PGARBOR_ALLOC_HDR_SIZE;
}

PG_EXPORT void *MemoryContextAlloc(MemoryContext ctx, size_t size) {
    return mcxt_alloc_impl(ctx, size, false);
}

PG_EXPORT void *MemoryContextAllocZero(MemoryContext ctx, size_t size) {
    return mcxt_alloc_impl(ctx, size, true);
}

PG_EXPORT void *palloc(size_t size) {
    return MemoryContextAlloc(CurrentMemoryContext, size);
}

PG_EXPORT void *palloc0(size_t size) {
    return MemoryContextAllocZero(CurrentMemoryContext, size);
}

PG_EXPORT void *pgarbor_palloc_array(size_t count, size_t elem_size) {
    size_t total = 0;
    if (!pgarbor_checked_mul(count, elem_size, &total)) {
        ereport(
            ERROR,
            (errcode(ERRCODE_OUT_OF_MEMORY),
             errmsg("memory allocation size overflow (%zu * %zu)", count, elem_size))
        );
    }
    return palloc(total);
}

PG_EXPORT void *pgarbor_palloc0_array(size_t count, size_t elem_size) {
    size_t total = 0;
    if (!pgarbor_checked_mul(count, elem_size, &total)) {
        ereport(
            ERROR,
            (errcode(ERRCODE_OUT_OF_MEMORY),
             errmsg("memory allocation size overflow (%zu * %zu)", count, elem_size))
        );
    }
    return palloc0(total);
}

PG_EXPORT void *repalloc(void *pointer, size_t size) {
    if (pointer == NULL) {
        return palloc(size);
    }
    if (size > MaxAllocSize || size > SIZE_MAX - PGARBOR_ALLOC_HDR_SIZE) {
        ereport(
            ERROR,
            (errcode(ERRCODE_OUT_OF_MEMORY),
             errmsg("invalid memory alloc request size %zu", size))
        );
    }
    PgarborAllocHeader *old_hdr =
        (PgarborAllocHeader *)((unsigned char *)pointer - PGARBOR_ALLOC_HDR_SIZE);
    if (old_hdr->magic != PGARBOR_ALLOC_MAGIC_LIVE) {
        fprintf(stderr, "pgarbor-pg-host: invalid or freed repalloc (magic=0x%" PRIx64 ")\n", old_hdr->magic);
        abort();
    }
    MemoryContext ctx = old_hdr->ctx;
    mcxt_unlink(old_hdr);
    size_t total = PGARBOR_ALLOC_HDR_SIZE + size;
    PgarborAllocHeader *new_hdr = (PgarborAllocHeader *)realloc(old_hdr, total);
    if (new_hdr == NULL) {
        /* Re-link old block so the arena reset still frees it without leaking. */
        mcxt_link(ctx, old_hdr);
        ereport(
            ERROR,
            (errcode(ERRCODE_OUT_OF_MEMORY), errmsg("out of memory"))
        );
    }
    new_hdr->magic = PGARBOR_ALLOC_MAGIC_LIVE;
    new_hdr->size = size;
    mcxt_link(ctx, new_hdr);
    return (unsigned char *)new_hdr + PGARBOR_ALLOC_HDR_SIZE;
}

PG_EXPORT void pfree(void *pointer) {
    if (pointer == NULL) {
        return;
    }
    PgarborAllocHeader *hdr =
        (PgarborAllocHeader *)((unsigned char *)pointer - PGARBOR_ALLOC_HDR_SIZE);
    if (hdr->magic != PGARBOR_ALLOC_MAGIC_LIVE) {
        fprintf(stderr, "pgarbor-pg-host: invalid or double pfree (magic=0x%" PRIx64 ")\n", hdr->magic);
        abort();
    }
    hdr->magic = PGARBOR_ALLOC_MAGIC_FREED;
    mcxt_unlink(hdr);
    hdr->ctx = NULL;
    free(hdr);
}

PG_EXPORT char *pstrdup(const char *in) {
    if (in == NULL) {
        ereport(ERROR, (errcode(ERRCODE_INVALID_PARAMETER_VALUE), errmsg("pstrdup called with NULL")));
    }
    size_t len = strlen(in);
    if (len >= MaxAllocSize) {
        ereport(ERROR, (errcode(ERRCODE_OUT_OF_MEMORY), errmsg("string too long for pstrdup")));
    }
    char *copy = (char *)palloc(len + 1);
    memcpy(copy, in, len + 1);
    return copy;
}

PG_EXPORT char *pnstrdup(const char *in, size_t len) {
    if (in == NULL) {
        ereport(ERROR, (errcode(ERRCODE_INVALID_PARAMETER_VALUE), errmsg("pnstrdup called with NULL")));
    }
    size_t actual = 0;
    while (actual < len && in[actual] != '\0') {
        actual++;
    }
    if (actual >= MaxAllocSize) {
        ereport(ERROR, (errcode(ERRCODE_OUT_OF_MEMORY), errmsg("string too long for pnstrdup")));
    }
    char *copy = (char *)palloc(actual + 1);
    if (actual > 0) {
        memcpy(copy, in, actual);
    }
    copy[actual] = '\0';
    return copy;
}

/* -------------------------------------------------------------------------- */
/* varlena / text helpers                                                     */
/* -------------------------------------------------------------------------- */

PG_EXPORT text *cstring_to_text_with_len(const char *s, int len) {
    if (len < 0) {
        ereport(
            ERROR,
            (errcode(ERRCODE_INVALID_PARAMETER_VALUE),
             errmsg("negative length %d in cstring_to_text_with_len", len))
        );
    }
    size_t ulen = (size_t)len;
    if (ulen > MaxAllocSize - (size_t)VARHDRSZ) {
        ereport(ERROR, (errcode(ERRCODE_OUT_OF_MEMORY), errmsg("text value too large")));
    }
    size_t total = (size_t)VARHDRSZ + ulen;
    text *result = (text *)palloc(total);
    SET_VARSIZE(result, total);
    if (ulen > 0 && s != NULL) {
        memcpy(VARDATA(result), s, ulen);
    }
    return result;
}

PG_EXPORT text *cstring_to_text(const char *s) {
    if (s == NULL) {
        ereport(
            ERROR,
            (errcode(ERRCODE_INVALID_PARAMETER_VALUE),
             errmsg("cstring_to_text called with NULL"))
        );
    }
    size_t len = strlen(s);
    if (len > (size_t)INT_MAX) {
        ereport(ERROR, (errcode(ERRCODE_OUT_OF_MEMORY), errmsg("text value too large")));
    }
    return cstring_to_text_with_len(s, (int)len);
}

PG_EXPORT char *text_to_cstring(const text *t) {
    if (t == NULL) {
        ereport(
            ERROR,
            (errcode(ERRCODE_INVALID_PARAMETER_VALUE),
             errmsg("text_to_cstring called with NULL"))
        );
    }
    size_t len = VARSIZE_ANY_EXHDR(t);
    if (len >= MaxAllocSize) {
        ereport(ERROR, (errcode(ERRCODE_OUT_OF_MEMORY), errmsg("text value too large")));
    }
    char *out = (char *)palloc(len + 1);
    if (len > 0) {
        memcpy(out, VARDATA_ANY(t), len);
    }
    out[len] = '\0';
    return out;
}

/* -------------------------------------------------------------------------- */
/* Custom GUC registry stub                                                   */
/* -------------------------------------------------------------------------- */

typedef struct GucStringEntry {
    char *name;
    char *short_desc;
    char *long_desc;
    char **value_addr;
    char *current_val;
    GucContext context;
    int flags;
    GucStringCheckHook check_hook;
    GucStringAssignHook assign_hook;
    GucShowHook show_hook;
} GucStringEntry;

static GucStringEntry *g_gucs = NULL;
static size_t g_gucs_len = 0;
static size_t g_gucs_cap = 0;

static char **g_retired_guc_strs = NULL;
static size_t g_retired_guc_strs_len = 0;
static size_t g_retired_guc_strs_cap = 0;

static void retire_guc_str(char *s) {
    if (s == NULL) {
        return;
    }
    if (g_retired_guc_strs_len == g_retired_guc_strs_cap) {
        size_t next = g_retired_guc_strs_cap == 0 ? 8 : g_retired_guc_strs_cap * 2;
        if (next > SIZE_MAX / sizeof(char *)) {
            /* Intentionally do not free(s): extensions may hold cached pointers. */
            fprintf(stderr, "pgarbor-pg-host: retired GUC string table overflow; leaking pointer to avoid UAF\n");
            return;
        }
        char **grown = (char **)realloc(g_retired_guc_strs, next * sizeof(char *));
        if (grown == NULL) {
            /* Intentionally do not free(s): extensions may hold cached pointers. */
            fprintf(stderr, "pgarbor-pg-host: out of memory growing retired GUC string table; leaking pointer to avoid UAF\n");
            return;
        }
        g_retired_guc_strs = grown;
        g_retired_guc_strs_cap = next;
    }
    g_retired_guc_strs[g_retired_guc_strs_len++] = s;
}

static void unretire_guc_str(char *s, size_t since) {
    if (s == NULL) {
        return;
    }
    for (size_t i = since; i < g_retired_guc_strs_len; i++) {
        if (g_retired_guc_strs[i] == s) {
            g_retired_guc_strs[i] = NULL;
            return;
        }
    }
}

static void rollback_gucs_to(size_t prev_len) {
    while (g_gucs_len > prev_len) {
        g_gucs_len--;
        if (g_gucs[g_gucs_len].value_addr != NULL) {
            *g_gucs[g_gucs_len].value_addr = NULL;
        }
        free(g_gucs[g_gucs_len].name);
        free(g_gucs[g_gucs_len].short_desc);
        free(g_gucs[g_gucs_len].long_desc);
        free(g_gucs[g_gucs_len].current_val);
        memset(&g_gucs[g_gucs_len], 0, sizeof(g_gucs[g_gucs_len]));
    }
}

static void rollback_init_state(
    void *prev_exec_start,
    void *prev_exec_run,
    void *prev_planner,
    void *prev_proc_util,
    size_t prev_bgworkers_len,
    uint64_t prev_shmem_bytes,
    const GucStringEntry *saved_gucs,
    size_t prev_gucs_len,
    size_t prev_retired_len,
    MemoryContext init_ctx
) {
    ExecutorStart_hook = prev_exec_start;
    ExecutorRun_hook = prev_exec_run;
    planner_hook = prev_planner;
    ProcessUtility_hook = prev_proc_util;
    while (g_bgworkers_len > prev_bgworkers_len) {
        g_bgworkers_len--;
        free(g_bgworkers[g_bgworkers_len]);
        g_bgworkers[g_bgworkers_len] = NULL;
    }
    g_shmem_bytes = prev_shmem_bytes;
    rollback_gucs_to(prev_gucs_len);
    if (saved_gucs != NULL) {
        for (size_t i = 0; i < prev_gucs_len; i++) {
            GucStringEntry *cur = &g_gucs[i];
            const GucStringEntry *prev = &saved_gucs[i];
            if (cur->short_desc != prev->short_desc) {
                retire_guc_str(cur->short_desc);
                unretire_guc_str(prev->short_desc, prev_retired_len);
            }
            if (cur->long_desc != prev->long_desc) {
                retire_guc_str(cur->long_desc);
                unretire_guc_str(prev->long_desc, prev_retired_len);
            }
            if (cur->current_val != prev->current_val) {
                retire_guc_str(cur->current_val);
                unretire_guc_str(prev->current_val, prev_retired_len);
            }
            *cur = *prev;
            if (cur->value_addr != NULL) {
                *cur->value_addr = cur->current_val;
            }
        }
    }
    pgarbor_mcxt_reset(init_ctx);
}

static GucStringEntry *find_guc(const char *name) {
    for (size_t i = 0; i < g_gucs_len; i++) {
        if (strcmp(g_gucs[i].name, name) == 0) {
            return &g_gucs[i];
        }
    }
    return NULL;
}

PG_EXPORT void DefineCustomStringVariable(
    const char *name,
    const char *short_desc,
    const char *long_desc,
    char **valueAddr,
    const char *bootValue,
    GucContext context,
    int flags,
    GucStringCheckHook check_hook,
    GucStringAssignHook assign_hook,
    GucShowHook show_hook
) {
    if (name == NULL || name[0] == '\0') {
        return;
    }
    /* Duplicate all strings before mutating any existing entry (OOM & alias safe). */
    char *new_short = (short_desc != NULL) ? xstrdup(short_desc) : NULL;
    if (short_desc != NULL && new_short == NULL) {
        return;
    }
    char *new_long = (long_desc != NULL) ? xstrdup(long_desc) : NULL;
    if (long_desc != NULL && new_long == NULL) {
        free(new_short);
        return;
    }
    char *new_val = (bootValue != NULL) ? xstrdup(bootValue) : NULL;
    if (bootValue != NULL && new_val == NULL) {
        free(new_short);
        free(new_long);
        return;
    }

    GucStringEntry *entry = find_guc(name);
    if (entry == NULL) {
        char *new_name = xstrdup(name);
        if (new_name == NULL) {
            free(new_short);
            free(new_long);
            free(new_val);
            return;
        }
        if (g_gucs_len == g_gucs_cap) {
            size_t next = g_gucs_cap == 0 ? 8 : g_gucs_cap * 2;
            if (next > SIZE_MAX / sizeof(GucStringEntry)) {
                free(new_name);
                free(new_short);
                free(new_long);
                free(new_val);
                return;
            }
            GucStringEntry *grown =
                (GucStringEntry *)realloc(g_gucs, next * sizeof(GucStringEntry));
            if (grown == NULL) {
                free(new_name);
                free(new_short);
                free(new_long);
                free(new_val);
                return;
            }
            g_gucs = grown;
            g_gucs_cap = next;
        }
        entry = &g_gucs[g_gucs_len++];
        memset(entry, 0, sizeof(*entry));
        entry->name = new_name;
    } else {
        /* Retire previous strings until cleanup_state() so cached pointers never UAF. */
        retire_guc_str(entry->short_desc);
        retire_guc_str(entry->long_desc);
        retire_guc_str(entry->current_val);
    }
    entry->short_desc = new_short;
    entry->long_desc = new_long;
    entry->value_addr = valueAddr;
    entry->current_val = new_val;
    entry->context = context;
    entry->flags = flags;
    entry->check_hook = check_hook;
    entry->assign_hook = assign_hook;
    entry->show_hook = show_hook;
    if (valueAddr != NULL) {
        *valueAddr = entry->current_val;
    }
}

PG_EXPORT void RegisterBackgroundWorker(const char *name) {
    if (name == NULL || name[0] == '\0') {
        return;
    }
    for (size_t i = 0; i < g_bgworkers_len; i++) {
        if (strcmp(g_bgworkers[i], name) == 0) {
            return;
        }
    }
    if (g_bgworkers_len == g_bgworkers_cap) {
        size_t next = g_bgworkers_cap == 0 ? 4 : g_bgworkers_cap * 2;
        if (next > SIZE_MAX / sizeof(char *)) {
            return;
        }
        char **grown = (char **)realloc(g_bgworkers, next * sizeof(char *));
        if (grown == NULL) {
            return;
        }
        g_bgworkers = grown;
        g_bgworkers_cap = next;
    }
    char *dup = xstrdup(name);
    if (dup == NULL) {
        return;
    }
    g_bgworkers[g_bgworkers_len++] = dup;
}

PG_EXPORT void RequestAddinShmemSpace(size_t bytes) {
    uint64_t add = (uint64_t)bytes;
    if (UINT64_MAX - g_shmem_bytes < add) {
        g_shmem_bytes = UINT64_MAX;
    } else {
        g_shmem_bytes += add;
    }
}

/* -------------------------------------------------------------------------- */
/* Growable byte buffer                                                       */
/* -------------------------------------------------------------------------- */

typedef struct StrBuf {
    char *data;
    size_t len;
    size_t cap;
    bool oom;
} StrBuf;

static void sb_init(StrBuf *sb) {
    sb->data = NULL;
    sb->len = 0;
    sb->cap = 0;
    sb->oom = false;
}

static void sb_free(StrBuf *sb) {
    free(sb->data);
    sb->data = NULL;
    sb->len = 0;
    sb->cap = 0;
    sb->oom = false;
}

static bool sb_reserve(StrBuf *sb, size_t extra) {
    if (sb->oom) {
        return false;
    }
    if (extra > SIZE_MAX - sb->len - 1) {
        sb->oom = true;
        return false;
    }
    size_t need = sb->len + extra + 1;
    if (need <= sb->cap) {
        return true;
    }
    size_t next = sb->cap == 0 ? 256 : sb->cap;
    while (next < need) {
        if (next > SIZE_MAX / 2) {
            next = need;
            break;
        }
        next *= 2;
    }
    bool first_alloc = (sb->data == NULL);
    char *grown = (char *)realloc(sb->data, next);
    if (grown == NULL) {
        sb->oom = true;
        return false;
    }
    sb->data = grown;
    sb->cap = next;
    if (first_alloc) {
        sb->data[sb->len] = '\0';
    }
    return true;
}

static void sb_push_bytes(StrBuf *sb, const char *src, size_t n) {
    if (!sb_reserve(sb, n)) {
        return;
    }
    if (n > 0) {
        memcpy(sb->data + sb->len, src, n);
        sb->len += n;
    }
    sb->data[sb->len] = '\0';
}

static void sb_push_char(StrBuf *sb, char c) {
    sb_push_bytes(sb, &c, 1);
}

static void sb_push_str(StrBuf *sb, const char *s) {
    if (s != NULL) {
        sb_push_bytes(sb, s, strlen(s));
    }
}

static void sb_push_fmt(StrBuf *sb, const char *fmt, ...) {
    if (sb->oom) {
        return;
    }
    va_list ap;
    va_start(ap, fmt);
    int needed = vsnprintf(NULL, 0, fmt, ap);
    va_end(ap);
    if (needed < 0) {
        sb->oom = true;
        return;
    }
    if (!sb_reserve(sb, (size_t)needed)) {
        return;
    }
    va_start(ap, fmt);
    vsnprintf(sb->data + sb->len, (size_t)needed + 1, fmt, ap);
    va_end(ap);
    sb->len += (size_t)needed;
}

static bool utf8_validate_and_json_len(
    const char *s,
    size_t len,
    size_t *out_encoded_len,
    bool *out_has_nul,
    bool *out_valid_utf8
) {
    size_t enc = 0;
    bool has_nul = false;
    bool valid = true;
    size_t i = 0;
    while (i < len) {
        unsigned char c = (unsigned char)s[i];
        if (c == 0) {
            has_nul = true;
            valid = false;
            break;
        }
        size_t add = 1;
        if (c < 0x80u) {
            switch (c) {
                case '"':
                case '\\':
                case '\b':
                case '\f':
                case '\n':
                case '\r':
                case '\t':
                    add = 2;
                    break;
                default:
                    if (c < 0x20u) {
                        add = 6;
                    }
                    break;
            }
            i++;
        } else {
            size_t need = 0;
            uint32_t cp = 0;
            uint32_t min_cp = 0;
            if (c >= 0xC2u && c <= 0xDFu) {
                need = 1;
                cp = (uint32_t)(c & 0x1Fu);
                min_cp = 0x80u;
            } else if (c >= 0xE0u && c <= 0xEFu) {
                need = 2;
                cp = (uint32_t)(c & 0x0Fu);
                min_cp = 0x800u;
            } else if (c >= 0xF0u && c <= 0xF4u) {
                need = 3;
                cp = (uint32_t)(c & 0x07u);
                min_cp = 0x10000u;
            } else {
                valid = false;
                break;
            }
            if (len - i - 1 < need) {
                valid = false;
                break;
            }
            for (size_t k = 1; k <= need; k++) {
                unsigned char cont = (unsigned char)s[i + k];
                if ((cont & 0xC0u) != 0x80u) {
                    valid = false;
                    break;
                }
                cp = (cp << 6) | (uint32_t)(cont & 0x3Fu);
            }
            if (!valid || cp < min_cp || cp > 0x10FFFFu || (cp >= 0xD800u && cp <= 0xDFFFu)) {
                valid = false;
                break;
            }
            add = 1 + need;
            i += add;
        }
        if (add > SIZE_MAX - enc) {
            enc = SIZE_MAX;
            break;
        }
        enc += add;
    }
    *out_encoded_len = enc;
    *out_has_nul = has_nul;
    *out_valid_utf8 = valid;
    return valid;
}

static void sb_push_json_bytes(StrBuf *sb, const char *s, size_t len) {
    sb_push_char(sb, '"');
    if (s != NULL) {
        for (size_t i = 0; i < len; i++) {
            unsigned char c = (unsigned char)s[i];
            switch (c) {
                case '"':
                    sb_push_bytes(sb, "\\\"", 2);
                    break;
                case '\\':
                    sb_push_bytes(sb, "\\\\", 2);
                    break;
                case '\b':
                    sb_push_bytes(sb, "\\b", 2);
                    break;
                case '\f':
                    sb_push_bytes(sb, "\\f", 2);
                    break;
                case '\n':
                    sb_push_bytes(sb, "\\n", 2);
                    break;
                case '\r':
                    sb_push_bytes(sb, "\\r", 2);
                    break;
                case '\t':
                    sb_push_bytes(sb, "\\t", 2);
                    break;
                default:
                    if (c < 0x20u) {
                        sb_push_fmt(sb, "\\u%04x", (unsigned int)c);
                    } else {
                        sb_push_char(sb, (char)c);
                    }
                    break;
            }
        }
    }
    sb_push_char(sb, '"');
}

static void sb_push_json_str(StrBuf *sb, const char *s) {
    sb_push_json_bytes(sb, s, s != NULL ? strlen(s) : 0);
}

static void sb_push_json_opt_str(StrBuf *sb, const char *s) {
    if (s == NULL) {
        sb_push_str(sb, "null");
    } else {
        sb_push_json_str(sb, s);
    }
}

/* -------------------------------------------------------------------------- */
/* Minimal strict JSON parser                                                 */
/* -------------------------------------------------------------------------- */

typedef enum JsonKind {
    JSON_NULL = 0,
    JSON_BOOL = 1,
    JSON_INT = 2,
    JSON_STRING = 3,
    JSON_ARRAY = 4,
    JSON_OBJECT = 5,
    JSON_UINT = 6,
} JsonKind;

typedef struct JsonVal JsonVal;

typedef struct JsonMember {
    char *key;
    JsonVal *val;
} JsonMember;

struct JsonVal {
    JsonKind kind;
    bool bool_val;
    int64_t int_val;
    uint64_t uint_val;
    char *str_val;
    JsonVal **items;
    size_t items_len;
    JsonMember *members;
    size_t members_len;
};

typedef struct JsonParser {
    const char *src;
    size_t len;
    size_t pos;
    int depth;
} JsonParser;

static void json_free(JsonVal *v) {
    if (v == NULL) {
        return;
    }
    switch (v->kind) {
        case JSON_STRING:
            free(v->str_val);
            break;
        case JSON_ARRAY:
            for (size_t i = 0; i < v->items_len; i++) {
                json_free(v->items[i]);
            }
            free(v->items);
            break;
        case JSON_OBJECT:
            for (size_t i = 0; i < v->members_len; i++) {
                free(v->members[i].key);
                json_free(v->members[i].val);
            }
            free(v->members);
            break;
        default:
            break;
    }
    free(v);
}

static void jp_skip_ws(JsonParser *p) {
    while (p->pos < p->len) {
        char c = p->src[p->pos];
        if (c == ' ' || c == '\t' || c == '\r' || c == '\n') {
            p->pos++;
        } else {
            break;
        }
    }
}

static bool jp_parse_hex4(JsonParser *p, uint32_t *out) {
    if (p->len - p->pos < 4) {
        return false;
    }
    uint32_t val = 0;
    for (int i = 0; i < 4; i++) {
        char c = p->src[p->pos + (size_t)i];
        uint32_t d = 0;
        if (c >= '0' && c <= '9') {
            d = (uint32_t)(c - '0');
        } else if (c >= 'a' && c <= 'f') {
            d = (uint32_t)(c - 'a' + 10);
        } else if (c >= 'A' && c <= 'F') {
            d = (uint32_t)(c - 'A' + 10);
        } else {
            return false;
        }
        val = (val << 4) | d;
    }
    p->pos += 4;
    *out = val;
    return true;
}

static void sb_push_utf8(StrBuf *sb, uint32_t cp) {
    if (cp <= 0x7Fu) {
        sb_push_char(sb, (char)cp);
    } else if (cp <= 0x7FFu) {
        sb_push_char(sb, (char)(0xC0u | (cp >> 6)));
        sb_push_char(sb, (char)(0x80u | (cp & 0x3Fu)));
    } else if (cp <= 0xFFFFu) {
        sb_push_char(sb, (char)(0xE0u | (cp >> 12)));
        sb_push_char(sb, (char)(0x80u | ((cp >> 6) & 0x3Fu)));
        sb_push_char(sb, (char)(0x80u | (cp & 0x3Fu)));
    } else if (cp <= 0x10FFFFu) {
        sb_push_char(sb, (char)(0xF0u | (cp >> 18)));
        sb_push_char(sb, (char)(0x80u | ((cp >> 12) & 0x3Fu)));
        sb_push_char(sb, (char)(0x80u | ((cp >> 6) & 0x3Fu)));
        sb_push_char(sb, (char)(0x80u | (cp & 0x3Fu)));
    }
}

static char *jp_parse_raw_string(JsonParser *p) {
    if (p->pos >= p->len || p->src[p->pos] != '"') {
        return NULL;
    }
    p->pos++;
    StrBuf sb;
    sb_init(&sb);
    if (!sb_reserve(&sb, 16)) {
        return NULL;
    }
    while (p->pos < p->len) {
        unsigned char c = (unsigned char)p->src[p->pos++];
        if (c == '"') {
            if (sb.oom) {
                sb_free(&sb);
                return NULL;
            }
            sb.data[sb.len] = '\0';
            return sb.data;
        }
        if (c < 0x20) {
            sb_free(&sb);
            return NULL;
        }
        if (c == '\\') {
            if (p->pos >= p->len) {
                sb_free(&sb);
                return NULL;
            }
            char esc = p->src[p->pos++];
            switch (esc) {
                case '"':
                case '\\':
                case '/':
                    sb_push_char(&sb, esc);
                    break;
                case 'b':
                    sb_push_char(&sb, '\b');
                    break;
                case 'f':
                    sb_push_char(&sb, '\f');
                    break;
                case 'n':
                    sb_push_char(&sb, '\n');
                    break;
                case 'r':
                    sb_push_char(&sb, '\r');
                    break;
                case 't':
                    sb_push_char(&sb, '\t');
                    break;
                case 'u': {
                    uint32_t hi = 0;
                    if (!jp_parse_hex4(p, &hi)) {
                        sb_free(&sb);
                        return NULL;
                    }
                    uint32_t cp = hi;
                    if (hi >= 0xD800u && hi <= 0xDBFFu) {
                        if (p->len - p->pos < 2 || p->src[p->pos] != '\\' || p->src[p->pos + 1] != 'u') {
                            sb_free(&sb);
                            return NULL;
                        }
                        p->pos += 2;
                        uint32_t lo = 0;
                        if (!jp_parse_hex4(p, &lo) || lo < 0xDC00u || lo > 0xDFFFu) {
                            sb_free(&sb);
                            return NULL;
                        }
                        cp = 0x10000u + (((hi - 0xD800u) << 10) | (lo - 0xDC00u));
                    } else if (hi >= 0xDC00u && hi <= 0xDFFFu) {
                        sb_free(&sb);
                        return NULL;
                    }
                    if (cp == 0) {
                        sb_free(&sb);
                        return NULL;
                    }
                    sb_push_utf8(&sb, cp);
                    break;
                }
                default:
                    sb_free(&sb);
                    return NULL;
            }
        } else if (c < 0x80) {
            sb_push_char(&sb, (char)c);
        } else {
            /* Strict RFC 3629 UTF-8 validation for multi-byte sequences. */
            size_t need = 0;
            uint32_t cp = 0;
            uint32_t min_cp = 0;
            if (c >= 0xC2 && c <= 0xDF) {
                need = 1;
                cp = (uint32_t)(c & 0x1Fu);
                min_cp = 0x80u;
            } else if (c >= 0xE0 && c <= 0xEF) {
                need = 2;
                cp = (uint32_t)(c & 0x0Fu);
                min_cp = 0x800u;
            } else if (c >= 0xF0 && c <= 0xF4) {
                need = 3;
                cp = (uint32_t)(c & 0x07u);
                min_cp = 0x10000u;
            } else {
                sb_free(&sb);
                return NULL;
            }
            if (p->len - p->pos < need) {
                sb_free(&sb);
                return NULL;
            }
            sb_push_char(&sb, (char)c);
            for (size_t i = 0; i < need; i++) {
                unsigned char cont = (unsigned char)p->src[p->pos++];
                if ((cont & 0xC0u) != 0x80u) {
                    sb_free(&sb);
                    return NULL;
                }
                cp = (cp << 6) | (uint32_t)(cont & 0x3Fu);
                sb_push_char(&sb, (char)cont);
            }
            if (cp < min_cp || cp > 0x10FFFFu || (cp >= 0xD800u && cp <= 0xDFFFu)) {
                sb_free(&sb);
                return NULL;
            }
        }
    }
    sb_free(&sb);
    return NULL;
}

static JsonVal *jp_parse_value(JsonParser *p);

static JsonVal *jp_parse_number(JsonParser *p) {
    size_t start = p->pos;
    if (p->pos < p->len && p->src[p->pos] == '-') {
        p->pos++;
    }
    if (p->pos >= p->len || p->src[p->pos] < '0' || p->src[p->pos] > '9') {
        return NULL;
    }
    if (p->src[p->pos] == '0') {
        p->pos++;
    } else {
        while (p->pos < p->len && p->src[p->pos] >= '0' && p->src[p->pos] <= '9') {
            p->pos++;
        }
    }
    size_t nlen = p->pos - start;
    /* INT64_MIN (-9223372036854775808) and UINT64_MAX (18446744073709551615) are both 20 bytes. */
    if (nlen == 0 || nlen > 20) {
        return NULL;
    }
    char buf[24];
    memcpy(buf, p->src + start, nlen);
    buf[nlen] = '\0';
    if (buf[0] == '-') {
        errno = 0;
        char *endptr = NULL;
        long long parsed = strtoll(buf, &endptr, 10);
        if (errno != 0 || endptr == buf || endptr != buf + nlen) {
            return NULL;
        }
        JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
        if (v == NULL) {
            return NULL;
        }
        v->kind = JSON_INT;
        v->int_val = (int64_t)parsed;
        return v;
    }
    if (buf[0] < '0' || buf[0] > '9') {
        return NULL;
    }
    errno = 0;
    char *endptr = NULL;
    unsigned long long parsed = strtoull(buf, &endptr, 10);
    if (errno != 0 || endptr == buf || endptr != buf + nlen) {
        return NULL;
    }
    JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
    if (v == NULL) {
        return NULL;
    }
    v->kind = JSON_UINT;
    v->uint_val = (uint64_t)parsed;
    return v;
}

static JsonVal *jp_parse_array(JsonParser *p) {
    p->pos++; /* '[' */
    JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
    if (v == NULL) {
        return NULL;
    }
    v->kind = JSON_ARRAY;
    jp_skip_ws(p);
    if (p->pos < p->len && p->src[p->pos] == ']') {
        p->pos++;
        return v;
    }
    size_t cap = 0;
    for (;;) {
        jp_skip_ws(p);
        JsonVal *item = jp_parse_value(p);
        if (item == NULL) {
            json_free(v);
            return NULL;
        }
        if (v->items_len == cap) {
            size_t next = cap == 0 ? 4 : cap * 2;
            if (next > SIZE_MAX / sizeof(JsonVal *)) {
                json_free(item);
                json_free(v);
                return NULL;
            }
            JsonVal **grown = (JsonVal **)realloc(v->items, next * sizeof(JsonVal *));
            if (grown == NULL) {
                json_free(item);
                json_free(v);
                return NULL;
            }
            v->items = grown;
            cap = next;
        }
        v->items[v->items_len++] = item;
        jp_skip_ws(p);
        if (p->pos >= p->len) {
            json_free(v);
            return NULL;
        }
        if (p->src[p->pos] == ']') {
            p->pos++;
            return v;
        }
        if (p->src[p->pos] != ',') {
            json_free(v);
            return NULL;
        }
        p->pos++;
    }
}

static JsonVal *jp_parse_object(JsonParser *p) {
    p->pos++; /* '{' */
    JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
    if (v == NULL) {
        return NULL;
    }
    v->kind = JSON_OBJECT;
    jp_skip_ws(p);
    if (p->pos < p->len && p->src[p->pos] == '}') {
        p->pos++;
        return v;
    }
    size_t cap = 0;
    for (;;) {
        jp_skip_ws(p);
        char *key = jp_parse_raw_string(p);
        if (key == NULL) {
            json_free(v);
            return NULL;
        }
        jp_skip_ws(p);
        if (p->pos >= p->len || p->src[p->pos] != ':') {
            free(key);
            json_free(v);
            return NULL;
        }
        p->pos++;
        jp_skip_ws(p);
        JsonVal *val = jp_parse_value(p);
        if (val == NULL) {
            free(key);
            json_free(v);
            return NULL;
        }
        if (v->members_len == cap) {
            size_t next = cap == 0 ? 8 : cap * 2;
            if (next > SIZE_MAX / sizeof(JsonMember)) {
                free(key);
                json_free(val);
                json_free(v);
                return NULL;
            }
            JsonMember *grown = (JsonMember *)realloc(v->members, next * sizeof(JsonMember));
            if (grown == NULL) {
                free(key);
                json_free(val);
                json_free(v);
                return NULL;
            }
            v->members = grown;
            cap = next;
        }
        v->members[v->members_len].key = key;
        v->members[v->members_len].val = val;
        v->members_len++;
        jp_skip_ws(p);
        if (p->pos >= p->len) {
            json_free(v);
            return NULL;
        }
        if (p->src[p->pos] == '}') {
            p->pos++;
            return v;
        }
        if (p->src[p->pos] != ',') {
            json_free(v);
            return NULL;
        }
        p->pos++;
    }
}

static JsonVal *jp_parse_value(JsonParser *p) {
    if (p->depth >= MAX_JSON_DEPTH) {
        return NULL;
    }
    jp_skip_ws(p);
    if (p->pos >= p->len) {
        return NULL;
    }
    char c = p->src[p->pos];
    if (c == '{') {
        p->depth++;
        JsonVal *v = jp_parse_object(p);
        p->depth--;
        return v;
    }
    if (c == '[') {
        p->depth++;
        JsonVal *v = jp_parse_array(p);
        p->depth--;
        return v;
    }
    if (c == '"') {
        char *s = jp_parse_raw_string(p);
        if (s == NULL) {
            return NULL;
        }
        JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
        if (v == NULL) {
            free(s);
            return NULL;
        }
        v->kind = JSON_STRING;
        v->str_val = s;
        return v;
    }
    if (c == 't' && p->len - p->pos >= 4 && memcmp(p->src + p->pos, "true", 4) == 0) {
        p->pos += 4;
        JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
        if (v != NULL) {
            v->kind = JSON_BOOL;
            v->bool_val = true;
        }
        return v;
    }
    if (c == 'f' && p->len - p->pos >= 5 && memcmp(p->src + p->pos, "false", 5) == 0) {
        p->pos += 5;
        JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
        if (v != NULL) {
            v->kind = JSON_BOOL;
            v->bool_val = false;
        }
        return v;
    }
    if (c == 'n' && p->len - p->pos >= 4 && memcmp(p->src + p->pos, "null", 4) == 0) {
        p->pos += 4;
        JsonVal *v = (JsonVal *)calloc(1, sizeof(JsonVal));
        if (v != NULL) {
            v->kind = JSON_NULL;
        }
        return v;
    }
    if (c == '-' || (c >= '0' && c <= '9')) {
        return jp_parse_number(p);
    }
    return NULL;
}

static JsonVal *json_parse(const char *src, size_t len) {
    JsonParser p = { src, len, 0, 0 };
    JsonVal *v = jp_parse_value(&p);
    if (v == NULL) {
        return NULL;
    }
    jp_skip_ws(&p);
    if (p.pos != p.len) {
        json_free(v);
        return NULL;
    }
    return v;
}

static const JsonVal *json_get(const JsonVal *obj, const char *key) {
    if (obj == NULL || obj->kind != JSON_OBJECT) {
        return NULL;
    }
    for (size_t i = 0; i < obj->members_len; i++) {
        if (strcmp(obj->members[i].key, key) == 0) {
            return obj->members[i].val;
        }
    }
    return NULL;
}

static const char *json_get_str(const JsonVal *obj, const char *key) {
    const JsonVal *v = json_get(obj, key);
    if (v == NULL || v->kind != JSON_STRING) {
        return NULL;
    }
    return v->str_val;
}

static bool json_get_u64(const JsonVal *obj, const char *key, uint64_t *out) {
    const JsonVal *v = json_get(obj, key);
    if (v == NULL) {
        return false;
    }
    if (v->kind == JSON_UINT) {
        *out = v->uint_val;
        return true;
    }
    if (v->kind == JSON_INT && v->int_val >= 0) {
        *out = (uint64_t)v->int_val;
        return true;
    }
    return false;
}

/* -------------------------------------------------------------------------- */
/* Length-framed socket I/O                                                   */
/* -------------------------------------------------------------------------- */

static bool read_all(int fd, void *buf, size_t n) {
    uint8_t *p = (uint8_t *)buf;
    size_t got = 0;
    while (got < n) {
        ssize_t r = read(fd, p + got, n - got);
        if (r < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (r == 0) {
            return false;
        }
        got += (size_t)r;
    }
    return true;
}

static bool write_all(int fd, const void *buf, size_t n) {
    const uint8_t *p = (const uint8_t *)buf;
    size_t sent = 0;
    while (sent < n) {
        ssize_t w = write(fd, p + sent, n - sent);
        if (w < 0) {
            if (errno == EINTR) {
                continue;
            }
            return false;
        }
        if (w == 0) {
            return false;
        }
        sent += (size_t)w;
    }
    return true;
}

static bool recv_frame(int fd, char **out_buf, size_t *out_len) {
    uint8_t hdr[4];
    if (!read_all(fd, hdr, sizeof(hdr))) {
        return false;
    }
    uint32_t len = (uint32_t)hdr[0]
        | ((uint32_t)hdr[1] << 8)
        | ((uint32_t)hdr[2] << 16)
        | ((uint32_t)hdr[3] << 24);
    if (len == 0 || len > MAX_FRAME_BYTES) {
        return false;
    }
    char *payload = (char *)malloc((size_t)len + 1);
    if (payload == NULL) {
        return false;
    }
    if (!read_all(fd, payload, (size_t)len)) {
        free(payload);
        return false;
    }
    payload[len] = '\0';
    *out_buf = payload;
    *out_len = (size_t)len;
    return true;
}

static bool send_frame(int fd, const char *payload, size_t len) {
    if (len == 0 || len > MAX_FRAME_BYTES) {
        return false;
    }
    uint32_t n = (uint32_t)len;
    uint8_t hdr[4];
    hdr[0] = (uint8_t)(n & 0xFFu);
    hdr[1] = (uint8_t)((n >> 8) & 0xFFu);
    hdr[2] = (uint8_t)((n >> 16) & 0xFFu);
    hdr[3] = (uint8_t)((n >> 24) & 0xFFu);
    return write_all(fd, hdr, sizeof(hdr)) && write_all(fd, payload, len);
}

static bool send_sb(const StrBuf *sb) {
    if (sb->oom || sb->data == NULL) {
        return false;
    }
    return send_frame(g_sock_fd, sb->data, sb->len);
}

/* -------------------------------------------------------------------------- */
/* Reply builders                                                             */
/* -------------------------------------------------------------------------- */

static bool send_error(
    uint64_t frame_id,
    const char *sqlstate,
    const char *message,
    const char *detail,
    const char *hint
) {
    StrBuf sb;
    sb_init(&sb);
    sb_push_fmt(&sb, "{\"op\":\"error\",\"frame_id\":%" PRIu64 ",\"sqlstate\":", frame_id);
    sb_push_json_str(&sb, sqlstate);
    sb_push_str(&sb, ",\"message\":");
    sb_push_json_str(&sb, message);
    sb_push_str(&sb, ",\"detail\":");
    sb_push_json_opt_str(&sb, detail);
    sb_push_str(&sb, ",\"hint\":");
    sb_push_json_opt_str(&sb, hint);
    sb_push_char(&sb, '}');
    bool ok = send_sb(&sb);
    sb_free(&sb);
    return ok;
}

static bool send_notice(
    uint64_t frame_id,
    const char *sqlstate,
    const char *message,
    const char *detail,
    const char *hint
) {
    StrBuf sb;
    sb_init(&sb);
    sb_push_fmt(&sb, "{\"op\":\"notice\",\"frame_id\":%" PRIu64 ",\"sqlstate\":", frame_id);
    sb_push_json_str(&sb, sqlstate);
    sb_push_str(&sb, ",\"message\":");
    sb_push_json_str(&sb, message);
    sb_push_str(&sb, ",\"detail\":");
    sb_push_json_opt_str(&sb, detail);
    sb_push_str(&sb, ",\"hint\":");
    sb_push_json_opt_str(&sb, hint);
    sb_push_char(&sb, '}');
    bool ok = send_sb(&sb);
    sb_free(&sb);
    return ok;
}

static bool send_value(uint64_t frame_id, const char *value) {
    StrBuf sb;
    sb_init(&sb);
    sb_push_fmt(&sb, "{\"op\":\"value\",\"frame_id\":%" PRIu64 ",\"value\":", frame_id);
    sb_push_json_opt_str(&sb, value);
    sb_push_char(&sb, '}');
    bool ok = send_sb(&sb);
    sb_free(&sb);
    return ok;
}

static bool send_checked_string_value(
    uint64_t frame_id,
    const char *s,
    size_t len,
    const char *too_large_msg
) {
    if (len > MAX_FRAME_BYTES || len > MaxAllocSize) {
        return send_error(frame_id, "54000", too_large_msg, NULL, NULL);
    }
    size_t encoded_len = 0;
    bool has_nul = false;
    bool valid_utf8 = false;
    utf8_validate_and_json_len(s, len, &encoded_len, &has_nul, &valid_utf8);
    if (has_nul) {
        return send_error(
            frame_id,
            "22021",
            "invalid byte sequence for encoding \"UTF8\": 0x00",
            NULL,
            NULL
        );
    }
    if (!valid_utf8) {
        return send_error(
            frame_id,
            "22021",
            "invalid byte sequence for encoding \"UTF8\"",
            NULL,
            NULL
        );
    }
    char prefix[64];
    int prefix_len = snprintf(
        prefix,
        sizeof(prefix),
        "{\"op\":\"value\",\"frame_id\":%" PRIu64 ",\"value\":",
        frame_id
    );
    if (prefix_len < 0 || (size_t)prefix_len >= sizeof(prefix)) {
        return send_error(frame_id, "XX000", "failed to format value frame header", NULL, NULL);
    }
    size_t overhead = (size_t)prefix_len + 3u; /* '"', '"', '}' */
    if (overhead > MAX_FRAME_BYTES || encoded_len > MAX_FRAME_BYTES - overhead) {
        return send_error(frame_id, "54000", too_large_msg, NULL, NULL);
    }
    StrBuf sb;
    sb_init(&sb);
    if (!sb_reserve(&sb, overhead + encoded_len)) {
        sb_free(&sb);
        return send_error(frame_id, "53200", "out of memory", NULL, NULL);
    }
    sb_push_bytes(&sb, prefix, (size_t)prefix_len);
    sb_push_json_bytes(&sb, s, len);
    sb_push_char(&sb, '}');
    bool ok = send_sb(&sb);
    sb_free(&sb);
    return ok;
}

static void sb_push_hook_snapshot(StrBuf *sb) {
    sb_push_str(sb, "{\"hooks\":{");
    sb_push_fmt(
        sb,
        "\"ExecutorStart_hook\":%" PRIu64
        ",\"ExecutorRun_hook\":%" PRIu64
        ",\"planner_hook\":%" PRIu64
        ",\"ProcessUtility_hook\":%" PRIu64,
        (uint64_t)(uintptr_t)ExecutorStart_hook,
        (uint64_t)(uintptr_t)ExecutorRun_hook,
        (uint64_t)(uintptr_t)planner_hook,
        (uint64_t)(uintptr_t)ProcessUtility_hook
    );
    sb_push_str(sb, "},\"bgworkers\":[");
    for (size_t i = 0; i < g_bgworkers_len; i++) {
        if (i > 0) {
            sb_push_char(sb, ',');
        }
        sb_push_json_str(sb, g_bgworkers[i]);
    }
    sb_push_fmt(sb, "],\"shmem_requests\":[],\"shmem_bytes\":%" PRIu64 "}", g_shmem_bytes);
}

static bool send_loaded(uint64_t frame_id, const char *library, const Pg_magic_struct *magic) {
    char abi[PG_MAGIC_ABI_EXTRA_LEN + 1];
    memcpy(abi, magic->abi_extra, PG_MAGIC_ABI_EXTRA_LEN);
    abi[PG_MAGIC_ABI_EXTRA_LEN] = '\0';

    StrBuf sb;
    sb_init(&sb);
    sb_push_fmt(&sb, "{\"op\":\"loaded\",\"frame_id\":%" PRIu64 ",\"library\":", frame_id);
    sb_push_json_str(&sb, library);
    sb_push_fmt(
        &sb,
        ",\"magic\":{\"len\":%" PRId32
        ",\"version\":%" PRId32
        ",\"funcmaxargs\":%" PRId32
        ",\"indexmaxkeys\":%" PRId32
        ",\"namedatalen\":%" PRId32
        ",\"float8byval\":%" PRId32
        ",\"abi_extra\":",
        magic->len,
        magic->version,
        magic->funcmaxargs,
        magic->indexmaxkeys,
        magic->namedatalen,
        magic->float8byval
    );
    sb_push_json_str(&sb, abi);
    sb_push_str(&sb, "},\"hooks\":");
    sb_push_hook_snapshot(&sb);
    sb_push_char(&sb, '}');
    bool ok = send_sb(&sb);
    sb_free(&sb);
    return ok;
}

/* -------------------------------------------------------------------------- */
/* Re-entrant SPI execute callback exposed to extensions                      */
/* -------------------------------------------------------------------------- */

PG_EXPORT int pgarbor_spi_execute(
    const char *sql,
    bool read_only,
    uint64_t count,
    char **out_val,
    char **out_err
) {
    if (out_val != NULL) {
        *out_val = NULL;
    }
    if (out_err != NULL) {
        *out_err = NULL;
    }
    if (sql == NULL) {
        if (out_err != NULL) {
            *out_err = xstrdup("SPI query string is NULL");
        }
        return -1;
    }
    if (g_sock_fd < 0 || !g_in_call) {
        if (out_err != NULL) {
            *out_err = xstrdup("pgarbor_spi_execute called outside active extension call");
        }
        return -1;
    }

    uint64_t call_id = g_next_call_id++;
    StrBuf sb;
    sb_init(&sb);
    sb_push_fmt(
        &sb,
        "{\"op\":\"spi_execute\",\"frame_id\":%" PRIu64 ",\"call_id\":%" PRIu64 ",\"sql\":",
        g_active_frame_id,
        call_id
    );
    sb_push_json_str(&sb, sql);
    sb_push_fmt(
        &sb,
        ",\"read_only\":%s,\"count\":%" PRIu64 "}",
        read_only ? "true" : "false",
        count
    );
    bool sent = send_sb(&sb);
    sb_free(&sb);
    if (!sent) {
        g_protocol_error = true;
        if (out_err != NULL) {
            *out_err = xstrdup("failed to send SPI execute frame");
        }
        return -1;
    }

    for (;;) {
        char *raw = NULL;
        size_t raw_len = 0;
        if (!recv_frame(g_sock_fd, &raw, &raw_len)) {
            g_protocol_error = true;
            if (out_err != NULL) {
                *out_err = xstrdup("failed to read SPI reply frame");
            }
            return -1;
        }
        JsonVal *msg = json_parse(raw, raw_len);
        free(raw);
        if (msg == NULL) {
            g_protocol_error = true;
            if (out_err != NULL) {
                *out_err = xstrdup("malformed JSON in SPI reply frame");
            }
            return -1;
        }

        const char *op = json_get_str(msg, "op");
        const char *lib = json_get_str(msg, "library");
        const char *sym = json_get_str(msg, "symbol");
        uint64_t fn_id = 0;
        uint64_t reply_frame_id = 0;
        const JsonVal *args = json_get(msg, "args");
        bool has_frame_id = json_get_u64(msg, "frame_id", &reply_frame_id);
        bool is_spi_call = op != NULL && strcmp(op, "call") == 0
            && lib != NULL && strcmp(lib, "$spi") == 0;
        bool matched = is_spi_call
            && sym != NULL
            && has_frame_id && reply_frame_id == g_active_frame_id
            && json_get_u64(msg, "fn_id", &fn_id) && fn_id == call_id
            && args != NULL && args->kind == JSON_ARRAY;
        if (!matched) {
            if (op != NULL && has_frame_id && !is_spi_call && reply_frame_id != g_active_frame_id) {
                bool err_sent = send_error(
                    reply_frame_id,
                    "08P01",
                    "nested RPC is not supported while awaiting SPI reply",
                    NULL,
                    NULL
                );
                json_free(msg);
                if (!err_sent) {
                    g_protocol_error = true;
                    if (out_err != NULL) {
                        *out_err = xstrdup("failed to send protocol error for nested RPC");
                    }
                    return -1;
                }
                continue;
            }
            json_free(msg);
            g_protocol_error = true;
            if (out_err != NULL) {
                *out_err = xstrdup("unexpected frame while awaiting SPI reply");
            }
            return -1;
        }

        if (strcmp(sym, "result") == 0) {
            if (out_val != NULL && args->items_len >= 1) {
                const JsonVal *first = args->items[0];
                if (first->kind == JSON_STRING) {
                    *out_val = xstrdup(first->str_val);
                }
            }
            json_free(msg);
            return 0;
        }

        if (strcmp(sym, "error") == 0) {
            const char *err_msg = "SPI execute failed";
            if (args->items_len >= 2 && args->items[1]->kind == JSON_STRING) {
                err_msg = args->items[1]->str_val;
            } else if (args->items_len >= 1 && args->items[0]->kind == JSON_STRING) {
                err_msg = args->items[0]->str_val;
            }
            if (out_err != NULL) {
                *out_err = xstrdup(err_msg);
            }
            json_free(msg);
            return -1;
        }

        json_free(msg);
        g_protocol_error = true;
        if (out_err != NULL) {
            *out_err = xstrdup("unknown $spi reply symbol");
        }
        return -1;
    }
}

/* -------------------------------------------------------------------------- */
/* Library registry & RPC handlers                                            */
/* -------------------------------------------------------------------------- */

static LoadedLib *find_lib(const char *name) {
    for (size_t i = 0; i < g_libs_len; i++) {
        if (strcmp(g_libs[i].requested_path, name) == 0
            || strcmp(g_libs[i].resolved_path, name) == 0) {
            return &g_libs[i];
        }
    }
    return NULL;
}

static char *expand_libdir(const char *path, const char *libdir) {
    if (strncmp(path, "$libdir", 7) == 0
        && (path[7] == '\0' || path[7] == '/')
        && libdir != NULL && libdir[0] != '\0') {
        size_t l1 = strlen(libdir);
        size_t l2 = strlen(path + 7);
        char *out = (char *)malloc(l1 + l2 + 1);
        if (out == NULL) {
            return NULL;
        }
        memcpy(out, libdir, l1);
        memcpy(out + l1, path + 7, l2 + 1);
        return out;
    }
    return xstrdup(path);
}

static void format_pg_version(int32_t version, char *buf, size_t buf_size) {
    if (version >= 100000) {
        int32_t major = version / 10000;
        int32_t minor = version % 10000;
        if (minor == 0) {
            snprintf(buf, buf_size, "%" PRId32, major);
        } else {
            snprintf(buf, buf_size, "%" PRId32 ".%" PRId32, major, minor);
        }
    } else if (version >= 100) {
        int32_t major = version / 100;
        int32_t minor = version % 100;
        if (minor == 0) {
            snprintf(buf, buf_size, "%" PRId32, major);
        } else {
            snprintf(buf, buf_size, "%" PRId32 ".%" PRId32, major, minor);
        }
    } else {
        snprintf(buf, buf_size, "%" PRId32, version);
    }
}

static bool send_magic_error(
    uint64_t frame_id,
    const char *path,
    const char *reason,
    const char *detail_fmt,
    ...
) {
    StrBuf msg;
    sb_init(&msg);
    sb_push_fmt(&msg, "incompatible library \"%s\": %s", path, reason);
    StrBuf detail;
    sb_init(&detail);
    va_list ap;
    va_start(ap, detail_fmt);
    int needed = vsnprintf(NULL, 0, detail_fmt, ap);
    va_end(ap);
    if (needed >= 0 && sb_reserve(&detail, (size_t)needed)) {
        va_start(ap, detail_fmt);
        vsnprintf(detail.data + detail.len, (size_t)needed + 1, detail_fmt, ap);
        va_end(ap);
        detail.len += (size_t)needed;
    }
    bool ok = send_error(
        frame_id,
        "XX000",
        msg.data != NULL ? msg.data : reason,
        detail.data,
        NULL
    );
    sb_free(&msg);
    sb_free(&detail);
    return ok;
}

static bool validate_magic_before_init(
    uint64_t frame_id,
    const char *path,
    const Pg_magic_struct *magic,
    Pg_magic_struct *out_saved,
    bool *out_sent_ok
) {
    int32_t magic_len = 0;
    memcpy(&magic_len, magic, sizeof(magic_len));
    if (magic_len != (int32_t)sizeof(Pg_magic_struct)) {
        *out_sent_ok = send_magic_error(
            frame_id,
            path,
            "magic block mismatch",
            "Magic block has length %" PRId32 ", expected %zu.",
            magic_len,
            sizeof(Pg_magic_struct)
        );
        return false;
    }
    Pg_magic_struct saved;
    memcpy(&saved, magic, sizeof(saved));
    if (saved.version != PG_VERSION_NUM) {
        char server_ver[32];
        char lib_ver[32];
        format_pg_version(PG_VERSION_NUM, server_ver, sizeof(server_ver));
        format_pg_version(saved.version, lib_ver, sizeof(lib_ver));
        *out_sent_ok = send_magic_error(
            frame_id,
            path,
            "version mismatch",
            "Server is version %s, library is version %s.",
            server_ver,
            lib_ver
        );
        return false;
    }
    if (saved.funcmaxargs != FUNC_MAX_ARGS) {
        *out_sent_ok = send_magic_error(
            frame_id,
            path,
            "magic block mismatch",
            "Server has FUNC_MAX_ARGS = %d, library has %" PRId32 ".",
            FUNC_MAX_ARGS,
            saved.funcmaxargs
        );
        return false;
    }
    if (saved.indexmaxkeys != INDEX_MAX_KEYS) {
        *out_sent_ok = send_magic_error(
            frame_id,
            path,
            "magic block mismatch",
            "Server has INDEX_MAX_KEYS = %d, library has %" PRId32 ".",
            INDEX_MAX_KEYS,
            saved.indexmaxkeys
        );
        return false;
    }
    if (saved.namedatalen != NAMEDATALEN) {
        *out_sent_ok = send_magic_error(
            frame_id,
            path,
            "magic block mismatch",
            "Server has NAMEDATALEN = %d, library has %" PRId32 ".",
            NAMEDATALEN,
            saved.namedatalen
        );
        return false;
    }
    if (saved.float8byval != FLOAT8PASSBYVAL) {
        *out_sent_ok = send_magic_error(
            frame_id,
            path,
            "magic block mismatch",
            "Server has FLOAT8PASSBYVAL = true, library has %s.",
            saved.float8byval != 0 ? "true" : "false"
        );
        return false;
    }
    char abi[PG_MAGIC_ABI_EXTRA_LEN + 1];
    memcpy(abi, saved.abi_extra, PG_MAGIC_ABI_EXTRA_LEN);
    abi[PG_MAGIC_ABI_EXTRA_LEN] = '\0';
    if (strcmp(abi, PG_ABI_EXTRA) != 0) {
        *out_sent_ok = send_magic_error(
            frame_id,
            path,
            "ABI mismatch",
            "Server expects ABI \"%s\", library has \"%s\".",
            PG_ABI_EXTRA,
            abi
        );
        return false;
    }
    *out_saved = saved;
    return true;
}

static bool handle_load(uint64_t frame_id, const JsonVal *req) {
    const char *path = json_get_str(req, "path");
    const char *libdir = json_get_str(req, "libdir");
    if (path == NULL || path[0] == '\0') {
        return send_error(frame_id, "22023", "missing library path in load request", NULL, NULL);
    }

    char *expanded = expand_libdir(path, libdir);
    if (expanded == NULL) {
        return send_error(frame_id, "53200", "out of memory", NULL, NULL);
    }
    char *canonical = realpath(expanded, NULL);
    char *resolved = canonical != NULL ? canonical : expanded;
    if (canonical != NULL) {
        free(expanded);
    }

    LoadedLib *existing = find_lib(resolved);
    if (existing != NULL) {
        free(resolved);
        return send_loaded(frame_id, path, &existing->magic);
    }

    /* RTLD_LOCAL isolates each extension's symbols from other extensions while
     * still resolving host ABI symbols exported with -rdynamic / -export_dynamic. */
    dlerror();
    void *handle = dlopen(resolved, RTLD_NOW | RTLD_LOCAL);
    if (handle == NULL) {
        const char *reason = dlerror();
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(
            &msg,
            "could not load library \"%s\": %s",
            path,
            reason != NULL ? reason : "unknown error"
        );
        bool ok = send_error(frame_id, "58P01", msg.data != NULL ? msg.data : "could not load library", NULL, NULL);
        sb_free(&msg);
        free(resolved);
        return ok;
    }

    typedef const Pg_magic_struct *(*PgMagicFunc)(void);
    dlerror();
    void *magic_sym = dlsym(handle, "Pg_magic_func");
    if (magic_sym == NULL) {
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "incompatible library \"%s\": missing magic block", path);
        bool ok = send_error(
            frame_id,
            "XX000",
            msg.data != NULL ? msg.data : "missing magic block",
            NULL,
            "Extension libraries are required to use the PG_MODULE_MAGIC macro."
        );
        sb_free(&msg);
        dlclose(handle);
        free(resolved);
        return ok;
    }

    PgMagicFunc magic_fn;
    memcpy(&magic_fn, &magic_sym, sizeof(magic_fn));
    const Pg_magic_struct *magic = magic_fn();
    if (magic == NULL) {
        dlclose(handle);
        free(resolved);
        return send_error(frame_id, "XX000", "Pg_magic_func returned NULL", NULL, NULL);
    }

    /* Validate magic length and every ABI field BEFORE invoking _PG_init. */
    Pg_magic_struct saved_magic;
    bool sent_ok = false;
    if (!validate_magic_before_init(frame_id, path, magic, &saved_magic, &sent_ok)) {
        dlclose(handle);
        free(resolved);
        return sent_ok;
    }

    /* Run _PG_init once if exported, in a resettable context guarded by PG_TRY / PG_CATCH. */
    struct MemoryContextData init_ctx = { NULL, "InitMemoryContext" };
    void *prev_exec_start = ExecutorStart_hook;
    void *prev_exec_run = ExecutorRun_hook;
    void *prev_planner = planner_hook;
    void *prev_proc_util = ProcessUtility_hook;
    size_t prev_bgworkers_len = g_bgworkers_len;
    uint64_t prev_shmem_bytes = g_shmem_bytes;
    size_t prev_gucs_len = g_gucs_len;
    size_t prev_retired_len = g_retired_guc_strs_len;
    GucStringEntry *saved_gucs = NULL;
    if (prev_gucs_len > 0) {
        if (prev_gucs_len > SIZE_MAX / sizeof(GucStringEntry)) {
            dlclose(handle);
            free(resolved);
            return send_error(frame_id, "53200", "out of memory", NULL, NULL);
        }
        saved_gucs = (GucStringEntry *)malloc(prev_gucs_len * sizeof(GucStringEntry));
        if (saved_gucs == NULL) {
            dlclose(handle);
            free(resolved);
            return send_error(frame_id, "53200", "out of memory", NULL, NULL);
        }
        memcpy(saved_gucs, g_gucs, prev_gucs_len * sizeof(GucStringEntry));
    }

    dlerror();
    void *init_sym = dlsym(handle, "_PG_init");
    if (init_sym != NULL) {
        typedef void (*PgInitFunc)(void);
        PgInitFunc init_fn;
        memcpy(&init_fn, &init_sym, sizeof(init_fn));
        MemoryContext volatile prev_ctx = CurrentMemoryContext;
        bool volatile init_failed = false;
        ErrorData init_err;
        memset(&init_err, 0, sizeof(init_err));
        CurrentMemoryContext = &init_ctx;
        PG_TRY();
        {
            init_fn();
        }
        PG_CATCH();
        {
            init_failed = true;
            const ErrorData *ed = pgarbor_current_error_data();
            if (ed != NULL) {
                init_err = *ed;
            }
            FlushErrorState();
        }
        PG_END_TRY();
        CurrentMemoryContext = prev_ctx;
        if (init_failed) {
            char sqlstate[6];
            decode_sqlstate(init_err.sqlerrcode, sqlstate);
            rollback_init_state(
                prev_exec_start,
                prev_exec_run,
                prev_planner,
                prev_proc_util,
                prev_bgworkers_len,
                prev_shmem_bytes,
                saved_gucs,
                prev_gucs_len,
                prev_retired_len,
                &init_ctx
            );
            free(saved_gucs);
            dlclose(handle);
            free(resolved);
            return send_error(
                frame_id,
                sqlstate,
                init_err.message,
                init_err.has_detail ? init_err.detail : NULL,
                init_err.has_hint ? init_err.hint : NULL
            );
        }
        FlushErrorState();
    }

    /* Record library entry. */
    if (g_libs_len == g_libs_cap) {
        size_t next = g_libs_cap == 0 ? 4 : g_libs_cap * 2;
        if (next > SIZE_MAX / sizeof(LoadedLib)) {
            rollback_init_state(
                prev_exec_start,
                prev_exec_run,
                prev_planner,
                prev_proc_util,
                prev_bgworkers_len,
                prev_shmem_bytes,
                saved_gucs,
                prev_gucs_len,
                prev_retired_len,
                &init_ctx
            );
            free(saved_gucs);
            dlclose(handle);
            free(resolved);
            return send_error(frame_id, "53200", "out of memory", NULL, NULL);
        }
        LoadedLib *grown = (LoadedLib *)realloc(g_libs, next * sizeof(LoadedLib));
        if (grown == NULL) {
            rollback_init_state(
                prev_exec_start,
                prev_exec_run,
                prev_planner,
                prev_proc_util,
                prev_bgworkers_len,
                prev_shmem_bytes,
                saved_gucs,
                prev_gucs_len,
                prev_retired_len,
                &init_ctx
            );
            free(saved_gucs);
            dlclose(handle);
            free(resolved);
            return send_error(frame_id, "53200", "out of memory", NULL, NULL);
        }
        g_libs = grown;
        g_libs_cap = next;
    }
    char *req_dup = xstrdup(path);
    if (req_dup == NULL) {
        rollback_init_state(
            prev_exec_start,
            prev_exec_run,
            prev_planner,
            prev_proc_util,
            prev_bgworkers_len,
            prev_shmem_bytes,
            saved_gucs,
            prev_gucs_len,
            prev_retired_len,
            &init_ctx
        );
        free(saved_gucs);
        dlclose(handle);
        free(resolved);
        return send_error(frame_id, "53200", "out of memory", NULL, NULL);
    }
    free(saved_gucs);
    /* Adopt long-lived _PG_init allocations into TopMemoryContext so they stay valid. */
    mcxt_adopt(TopMemoryContext, &init_ctx);
    g_libs[g_libs_len].requested_path = req_dup;
    g_libs[g_libs_len].resolved_path = resolved;
    g_libs[g_libs_len].handle = handle;
    g_libs[g_libs_len].magic = saved_magic;
    g_libs_len++;

    return send_loaded(frame_id, path, &saved_magic);
}

static bool handle_call(uint64_t frame_id, const JsonVal *req) {
    const char *library = json_get_str(req, "library");
    const char *symbol = json_get_str(req, "symbol");
    const JsonVal *args = json_get(req, "args");
    if (library == NULL || symbol == NULL || args == NULL || args->kind != JSON_ARRAY) {
        return send_error(frame_id, "22023", "invalid call request", NULL, NULL);
    }
    if (args->items_len > FUNC_MAX_ARGS) {
        return send_error(frame_id, "54023", "too many function arguments", NULL, NULL);
    }

    LoadedLib *lib = find_lib(library);
    if (lib == NULL) {
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "library \"%s\" is not loaded", library);
        bool ok = send_error(frame_id, "58P01", msg.data != NULL ? msg.data : "library not loaded", NULL, NULL);
        sb_free(&msg);
        return ok;
    }

    StrBuf finfo_name;
    sb_init(&finfo_name);
    sb_push_fmt(&finfo_name, "pg_finfo_%s", symbol);
    if (finfo_name.oom) {
        sb_free(&finfo_name);
        return send_error(frame_id, "53200", "out of memory", NULL, NULL);
    }
    dlerror();
    void *finfo_sym = dlsym(lib->handle, finfo_name.data);
    sb_free(&finfo_name);
    if (finfo_sym == NULL) {
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "could not find function information for function \"%s\"", symbol);
        bool ok = send_error(
            frame_id,
            "XX000",
            msg.data != NULL ? msg.data : "missing function info",
            NULL,
            "SQL-callable functions need an accompanying PG_FUNCTION_INFO_V1(funcname)."
        );
        sb_free(&msg);
        return ok;
    }

    typedef const Pg_finfo_record *(*PgFinfoFunc)(void);
    PgFinfoFunc finfo_fn;
    memcpy(&finfo_fn, &finfo_sym, sizeof(finfo_fn));
    const Pg_finfo_record *finfo = finfo_fn();
    if (finfo == NULL || finfo->api_version != 1) {
        return send_error(frame_id, "XX000", "unsupported function info api_version", NULL, NULL);
    }

    dlerror();
    void *fn_sym = dlsym(lib->handle, symbol);
    if (fn_sym == NULL) {
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "could not find function \"%s\" in file \"%s\"", symbol, library);
        bool ok = send_error(frame_id, "42883", msg.data != NULL ? msg.data : "function not found", NULL, NULL);
        sb_free(&msg);
        return ok;
    }

    PGFunction fn;
    memcpy(&fn, &fn_sym, sizeof(fn));

    FunctionCallInfoBaseData fcinfo;
    memset(&fcinfo, 0, sizeof(fcinfo));
    fcinfo.nargs = (int16_t)args->items_len;
    for (size_t i = 0; i < args->items_len; i++) {
        const JsonVal *a = args->items[i];
        if (a->kind == JSON_NULL) {
            fcinfo.args[i].isnull = true;
            fcinfo.args[i].raw_text = NULL;
            fcinfo.args[i].value = 0;
        } else if (a->kind == JSON_STRING) {
            fcinfo.args[i].isnull = false;
            fcinfo.args[i].raw_text = a->str_val;
            fcinfo.args[i].value = (Datum)(uintptr_t)a->str_val;
        } else {
            return send_error(frame_id, "22023", "function arguments must be string or null", NULL, NULL);
        }
    }

    struct MemoryContextData *volatile call_ctx =
        (struct MemoryContextData *)calloc(1, sizeof(struct MemoryContextData));
    if (call_ctx == NULL) {
        return send_error(frame_id, "53200", "out of memory", NULL, NULL);
    }
    call_ctx->name = "CallMemoryContext";

    MemoryContext volatile prev_ctx = CurrentMemoryContext;
    bool volatile prev_in_call = g_in_call;
    uint64_t volatile prev_frame_id = g_active_frame_id;
    uint64_t volatile prev_call_id = g_next_call_id;
    CurrentMemoryContext = call_ctx;
    g_in_call = true;
    g_active_frame_id = frame_id;
    g_next_call_id = 1;

    bool volatile call_failed = false;
    Datum volatile ret = 0;
    ErrorData err_copy;
    memset(&err_copy, 0, sizeof(err_copy));

    PG_TRY();
    {
        ret = fn(&fcinfo);
    }
    PG_CATCH();
    {
        call_failed = true;
        const ErrorData *ed = pgarbor_current_error_data();
        if (ed != NULL) {
            err_copy = *ed;
        }
        FlushErrorState();
    }
    PG_END_TRY();

    if (!call_failed && !prev_in_call) {
        FlushErrorState();
    }

    g_in_call = prev_in_call;
    g_active_frame_id = prev_frame_id;
    g_next_call_id = prev_call_id;

    if (call_failed) {
        pgarbor_mcxt_reset(call_ctx);
        free(call_ctx);
        CurrentMemoryContext = prev_ctx;
        char sqlstate[6];
        decode_sqlstate(err_copy.sqlerrcode, sqlstate);
        return send_error(
            frame_id,
            sqlstate,
            err_copy.message,
            err_copy.has_detail ? err_copy.detail : NULL,
            err_copy.has_hint ? err_copy.hint : NULL
        );
    }

    bool ok = false;
    if (fcinfo.isnull || fcinfo.pgarbor_ret_kind == PGARBOR_RET_NULL) {
        ok = send_value(frame_id, NULL);
    } else {
        switch (fcinfo.pgarbor_ret_kind) {
            case PGARBOR_RET_INT32: {
                char buf[32];
                snprintf(buf, sizeof(buf), "%" PRId32, (int32_t)(uint32_t)ret);
                ok = send_value(frame_id, buf);
                break;
            }
            case PGARBOR_RET_INT64: {
                char buf[32];
                snprintf(buf, sizeof(buf), "%" PRId64, (int64_t)(uint64_t)ret);
                ok = send_value(frame_id, buf);
                break;
            }
            case PGARBOR_RET_CSTRING: {
                const char *s = (const char *)(uintptr_t)ret;
                if (s == NULL) {
                    ok = send_value(frame_id, NULL);
                } else {
                    size_t slen = strnlen(s, MAX_FRAME_BYTES + 1);
                    ok = send_checked_string_value(
                        frame_id,
                        s,
                        slen,
                        "cstring return value exceeds maximum allowed size"
                    );
                }
                break;
            }
            case PGARBOR_RET_TEXT: {
                const text *t = (const text *)(uintptr_t)ret;
                if (t == NULL) {
                    ok = send_value(frame_id, NULL);
                } else {
                    size_t tlen = VARSIZE_ANY_EXHDR(t);
                    ok = send_checked_string_value(
                        frame_id,
                        tlen > 0 ? VARDATA_ANY(t) : "",
                        tlen,
                        "text return value exceeds maximum allowed size"
                    );
                }
                break;
            }
            default:
                ok = send_error(
                    frame_id,
                    "XX000",
                    "extension function returned without setting PG_RETURN_* metadata",
                    NULL,
                    NULL
                );
                break;
        }
    }

    /* Reset the per-call arena AFTER reply serialization so returned pointers stay valid. */
    pgarbor_mcxt_reset(call_ctx);
    free(call_ctx);
    CurrentMemoryContext = prev_ctx;
    return ok;
}

static bool handle_set_guc(uint64_t frame_id, const JsonVal *req) {
    const char *name = json_get_str(req, "name");
    const char *value = json_get_str(req, "value");
    if (name == NULL || value == NULL) {
        return send_value(frame_id, NULL);
    }
    GucStringEntry *entry = find_guc(name);
    if (entry == NULL) {
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "unrecognized configuration parameter \"%s\"", name);
        bool ok = send_error(
            frame_id,
            "42704",
            msg.data != NULL ? msg.data : "unrecognized configuration parameter",
            NULL,
            NULL
        );
        sb_free(&msg);
        return ok;
    }

    /* Enforce GucContext fail-closed before touching hooks or value storage. */
    if (entry->context == PGC_SUSET) {
        const JsonVal *su_val = json_get(req, "is_superuser");
        bool is_su = (su_val != NULL && su_val->kind == JSON_BOOL && su_val->bool_val);
        if (!is_su) {
            StrBuf msg;
            sb_init(&msg);
            sb_push_fmt(&msg, "permission denied to set parameter \"%s\"", name);
            bool ok = send_error(
                frame_id,
                "42501",
                msg.data != NULL ? msg.data : "permission denied to set parameter",
                NULL,
                NULL
            );
            sb_free(&msg);
            return ok;
        }
    } else if (entry->context != PGC_USERSET) {
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "parameter \"%s\" cannot be changed now", name);
        bool ok = send_error(
            frame_id,
            "55P02",
            msg.data != NULL ? msg.data : "parameter cannot be changed now",
            NULL,
            NULL
        );
        sb_free(&msg);
        return ok;
    }

    char *orig_candidate = xstrdup(value);
    if (orig_candidate == NULL) {
        return send_error(frame_id, "53200", "out of memory", NULL, NULL);
    }

    struct MemoryContextData guc_ctx = { NULL, "GucCheckContext" };
    MemoryContext volatile prev_ctx = CurrentMemoryContext;
    CurrentMemoryContext = &guc_ctx;

    char *hook_val = orig_candidate;
    void *extra = NULL;
    bool volatile check_ok = true;
    bool volatile check_threw = false;
    ErrorData err_copy;
    memset(&err_copy, 0, sizeof(err_copy));

    if (entry->check_hook != NULL) {
        PG_TRY();
        {
            check_ok = entry->check_hook(&hook_val, &extra, 0);
        }
        PG_CATCH();
        {
            check_threw = true;
            const ErrorData *ed = pgarbor_current_error_data();
            if (ed != NULL) {
                err_copy = *ed;
            }
            FlushErrorState();
        }
        PG_END_TRY();
    }

    if (check_threw) {
        pgarbor_mcxt_reset(&guc_ctx);
        CurrentMemoryContext = prev_ctx;
        free(orig_candidate);
        char sqlstate[6];
        decode_sqlstate(err_copy.sqlerrcode, sqlstate);
        return send_error(
            frame_id,
            sqlstate,
            err_copy.message,
            err_copy.has_detail ? err_copy.detail : NULL,
            err_copy.has_hint ? err_copy.hint : NULL
        );
    }
    if (!check_ok) {
        FlushErrorState();
        pgarbor_mcxt_reset(&guc_ctx);
        CurrentMemoryContext = prev_ctx;
        free(orig_candidate);
        return send_error(frame_id, "22023", "invalid value for parameter", name, NULL);
    }

    /*
     * Copy *newval safely when check_hook replaces the pointer so we never call
     * free() on a palloc()'d or static string returned by the extension hook.
     */
    char *accepted = NULL;
    if (hook_val == orig_candidate) {
        accepted = orig_candidate;
        orig_candidate = NULL;
    } else if (hook_val != NULL) {
        accepted = xstrdup(hook_val);
        if (accepted == NULL) {
            pgarbor_mcxt_reset(&guc_ctx);
            CurrentMemoryContext = prev_ctx;
            free(orig_candidate);
            return send_error(frame_id, "53200", "out of memory", NULL, NULL);
        }
    }

    /* Re-lookup in case check_hook called DefineCustomStringVariable and reallocated g_gucs. */
    entry = find_guc(name);
    if (entry == NULL) {
        pgarbor_mcxt_reset(&guc_ctx);
        CurrentMemoryContext = prev_ctx;
        free(orig_candidate);
        free(accepted);
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "unrecognized configuration parameter \"%s\"", name);
        bool ok = send_error(
            frame_id,
            "42704",
            msg.data != NULL ? msg.data : "unrecognized configuration parameter",
            NULL,
            NULL
        );
        sb_free(&msg);
        return ok;
    }

    bool volatile assign_threw = false;
    memset(&err_copy, 0, sizeof(err_copy));
    if (entry->assign_hook != NULL) {
        PG_TRY();
        {
            entry->assign_hook(accepted, extra);
        }
        PG_CATCH();
        {
            assign_threw = true;
            const ErrorData *ed = pgarbor_current_error_data();
            if (ed != NULL) {
                err_copy = *ed;
            }
            FlushErrorState();
        }
        PG_END_TRY();
    }

    FlushErrorState();
    pgarbor_mcxt_reset(&guc_ctx);
    CurrentMemoryContext = prev_ctx;
    free(orig_candidate);

    if (assign_threw) {
        retire_guc_str(accepted);
        char sqlstate[6];
        decode_sqlstate(err_copy.sqlerrcode, sqlstate);
        return send_error(
            frame_id,
            sqlstate,
            err_copy.message,
            err_copy.has_detail ? err_copy.detail : NULL,
            err_copy.has_hint ? err_copy.hint : NULL
        );
    }

    /* Re-lookup in case assign_hook called DefineCustomStringVariable and reallocated g_gucs. */
    entry = find_guc(name);
    if (entry == NULL) {
        retire_guc_str(accepted);
        StrBuf msg;
        sb_init(&msg);
        sb_push_fmt(&msg, "unrecognized configuration parameter \"%s\"", name);
        bool ok = send_error(
            frame_id,
            "42704",
            msg.data != NULL ? msg.data : "unrecognized configuration parameter",
            NULL,
            NULL
        );
        sb_free(&msg);
        return ok;
    }

    char *old_val = entry->current_val;
    entry->current_val = accepted;
    if (entry->value_addr != NULL) {
        *entry->value_addr = entry->current_val;
    }
    retire_guc_str(old_val);
    return send_value(frame_id, NULL);
}

static void cleanup_state(void) {
    for (size_t i = 0; i < g_libs_len; i++) {
        free(g_libs[i].requested_path);
        free(g_libs[i].resolved_path);
        /* Intentionally do not dlclose before exit so loaded static pointers stay valid. */
    }
    free(g_libs);
    g_libs = NULL;
    g_libs_len = 0;
    g_libs_cap = 0;

    for (size_t i = 0; i < g_bgworkers_len; i++) {
        free(g_bgworkers[i]);
    }
    free(g_bgworkers);
    g_bgworkers = NULL;
    g_bgworkers_len = 0;
    g_bgworkers_cap = 0;

    for (size_t i = 0; i < g_gucs_len; i++) {
        free(g_gucs[i].name);
        free(g_gucs[i].short_desc);
        free(g_gucs[i].long_desc);
        free(g_gucs[i].current_val);
    }
    free(g_gucs);
    g_gucs = NULL;
    g_gucs_len = 0;
    g_gucs_cap = 0;

    for (size_t i = 0; i < g_retired_guc_strs_len; i++) {
        free(g_retired_guc_strs[i]);
    }
    free(g_retired_guc_strs);
    g_retired_guc_strs = NULL;
    g_retired_guc_strs_len = 0;
    g_retired_guc_strs_cap = 0;

    pgarbor_mcxt_reset(&g_top_memory_context);
}

static int connect_unix_socket(const char *path) {
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    if (strlen(path) >= sizeof(addr.sun_path)) {
        fprintf(stderr, "pgarbor-pg-host: socket path too long\n");
        return -1;
    }
    int fd = socket(AF_UNIX, SOCK_STREAM, 0);
    if (fd < 0) {
        fprintf(stderr, "pgarbor-pg-host: socket() failed: %s\n", strerror(errno));
        return -1;
    }
    addr.sun_family = AF_UNIX;
    memcpy(addr.sun_path, path, strlen(path) + 1);
    if (connect(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        fprintf(stderr, "pgarbor-pg-host: connect(%s) failed: %s\n", path, strerror(errno));
        close(fd);
        return -1;
    }
    return fd;
}

int main(int argc, char **argv) {
    const char *sock_path = NULL;
    for (int i = 1; i < argc; i++) {
        if (strcmp(argv[i], "--socket") == 0 && i + 1 < argc) {
            sock_path = argv[++i];
        } else {
            fprintf(stderr, "usage: %s --socket <unix_path>\n", argv[0]);
            return 2;
        }
    }
    if (sock_path == NULL || sock_path[0] == '\0') {
        fprintf(stderr, "usage: %s --socket <unix_path>\n", argv[0]);
        return 2;
    }

    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = SIG_IGN;
    if (sigaction(SIGPIPE, &sa, NULL) != 0) {
        fprintf(stderr, "pgarbor-pg-host: sigaction(SIGPIPE) failed: %s\n", strerror(errno));
        return 1;
    }

    g_sock_fd = connect_unix_socket(sock_path);
    if (g_sock_fd < 0) {
        return 1;
    }

    int exit_code = 0;
    for (;;) {
        char *raw = NULL;
        size_t raw_len = 0;
        if (!recv_frame(g_sock_fd, &raw, &raw_len)) {
            /* EOF or framing error terminates the host worker. */
            exit_code = 1;
            break;
        }
        JsonVal *req = json_parse(raw, raw_len);
        free(raw);
        if (req == NULL) {
            exit_code = 1;
            break;
        }
        const char *op = json_get_str(req, "op");
        uint64_t frame_id = 0;
        if (op == NULL || !json_get_u64(req, "frame_id", &frame_id)) {
            json_free(req);
            exit_code = 1;
            break;
        }

        bool ok = false;
        bool should_exit = false;
        if (strcmp(op, "load") == 0) {
            ok = handle_load(frame_id, req);
        } else if (strcmp(op, "call") == 0) {
            ok = handle_call(frame_id, req);
        } else if (strcmp(op, "set_guc") == 0) {
            ok = handle_set_guc(frame_id, req);
        } else if (strcmp(op, "invalidate") == 0) {
            ok = send_value(frame_id, NULL);
        } else if (strcmp(op, "shutdown") == 0) {
            ok = send_value(frame_id, NULL);
            should_exit = true;
        } else {
            ok = send_error(frame_id, "0A000", "unsupported host operation", NULL, NULL);
        }

        FlushErrorState();
        json_free(req);
        if (!ok || g_protocol_error) {
            exit_code = 1;
            break;
        }
        if (should_exit) {
            exit_code = 0;
            break;
        }
    }

    close(g_sock_fd);
    g_sock_fd = -1;
    cleanup_state();
    return exit_code;
}
