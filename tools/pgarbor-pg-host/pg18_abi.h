/*
 * Minimal PostgreSQL 18.7 C ABI header for PGArbor's out-of-process host
 * (tools/pgarbor-pg-host).
 *
 * Binary layout of Pg_magic_struct matches crates/pgarbor-exec/src/ext_host/magic.rs:
 *   offset  0: int32_t len          = 56
 *   offset  4: int32_t version      = 180000
 *   offset  8: int32_t funcmaxargs  = 100
 *   offset 12: int32_t indexmaxkeys = 32
 *   offset 16: int32_t namedatalen  = 64
 *   offset 20: int32_t float8byval  = 1
 *   offset 24: char    abi_extra[32]= "PGArbor-18-IPC" (NUL-padded)
 *   total size = 56 bytes
 *
 * Calling / ownership conventions:
 * - Return values carry explicit PgArborRetKind metadata in fcinfo->pgarbor_ret_kind,
 *   populated by PG_RETURN_INT32 / PG_RETURN_INT64 / PG_RETURN_CSTRING / PG_RETURN_NULL.
 * - PG_RETURN_CSTRING pointers are borrowed by the host for the duration of reply
 *   serialization and are NOT freed by the host. Extensions should return literals,
 *   static buffers, or extension-managed storage.
 * - Argument values arrive over JSON IPC as text (or NULL). NullableDatum stores both
 *   Datum value and raw_text so PG_GETARG_INT32 / PG_GETARG_INT64 / PG_GETARG_CSTRING
 *   all operate safely with zero undefined behavior.
 * - pgarbor_spi_execute() allocates *out_val or *out_err with malloc(); the caller owns
 *   and should free() them when done.
 */
#ifndef PGARBOR_PG18_ABI_H
#define PGARBOR_PG18_ABI_H

#if !defined(_POSIX_C_SOURCE) && !defined(_GNU_SOURCE) && !defined(_DARWIN_C_SOURCE)
#define _POSIX_C_SOURCE 200809L
#endif

#include <errno.h>
#include <limits.h>
#include <setjmp.h>
#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#ifdef __cplusplus
extern "C" {
#endif

#if defined(__GNUC__) || defined(__clang__)
#define PG_EXPORT __attribute__((visibility("default")))
#else
#define PG_EXPORT
#endif

#ifndef PG_VERSION_NUM
#define PG_VERSION_NUM 180000
#endif

#ifndef FUNC_MAX_ARGS
#define FUNC_MAX_ARGS 100
#endif

#ifndef INDEX_MAX_KEYS
#define INDEX_MAX_KEYS 32
#endif

#ifndef NAMEDATALEN
#define NAMEDATALEN 64
#endif

#ifndef FLOAT8PASSBYVAL
#define FLOAT8PASSBYVAL 1
#endif

#ifndef PG_ABI_EXTRA
#define PG_ABI_EXTRA "PGArbor-18-IPC"
#endif

#define PG_MAGIC_ABI_EXTRA_LEN 32

typedef struct Pg_magic_struct {
    int32_t len;
    int32_t version;
    int32_t funcmaxargs;
    int32_t indexmaxkeys;
    int32_t namedatalen;
    int32_t float8byval;
    char abi_extra[PG_MAGIC_ABI_EXTRA_LEN];
} Pg_magic_struct;

#if defined(__STDC_VERSION__) && __STDC_VERSION__ >= 201112L
_Static_assert(sizeof(Pg_magic_struct) == 56, "Pg_magic_struct must be 56 bytes");
_Static_assert(offsetof(Pg_magic_struct, len) == 0, "len offset");
_Static_assert(offsetof(Pg_magic_struct, version) == 4, "version offset");
_Static_assert(offsetof(Pg_magic_struct, funcmaxargs) == 8, "funcmaxargs offset");
_Static_assert(offsetof(Pg_magic_struct, indexmaxkeys) == 12, "indexmaxkeys offset");
_Static_assert(offsetof(Pg_magic_struct, namedatalen) == 16, "namedatalen offset");
_Static_assert(offsetof(Pg_magic_struct, float8byval) == 20, "float8byval offset");
_Static_assert(offsetof(Pg_magic_struct, abi_extra) == 24, "abi_extra offset");
#endif

#define PG_MODULE_MAGIC_DATA                                                     \
    {                                                                            \
        (int32_t) sizeof(Pg_magic_struct), PG_VERSION_NUM, FUNC_MAX_ARGS,        \
        INDEX_MAX_KEYS, NAMEDATALEN, FLOAT8PASSBYVAL, PG_ABI_EXTRA               \
    }

#define PG_MODULE_MAGIC                                                          \
    PG_EXPORT const Pg_magic_struct *Pg_magic_func(void);                        \
    const Pg_magic_struct *Pg_magic_func(void) {                                 \
        static const Pg_magic_struct Pg_magic_data = PG_MODULE_MAGIC_DATA;       \
        return &Pg_magic_data;                                                   \
    }                                                                            \
    extern int no_such_variable

typedef uintptr_t Datum;

typedef struct Pg_finfo_record {
    int32_t api_version;
} Pg_finfo_record;

typedef enum PgArborRetKind {
    PGARBOR_RET_UNSPECIFIED = 0,
    PGARBOR_RET_INT32 = 1,
    PGARBOR_RET_INT64 = 2,
    PGARBOR_RET_CSTRING = 3,
    PGARBOR_RET_NULL = 4,
    PGARBOR_RET_TEXT = 5,
} PgArborRetKind;

typedef struct NullableDatum {
    Datum value;
    bool isnull;
    const char *raw_text;
} NullableDatum;

typedef struct FunctionCallInfoBaseData {
    int16_t nargs;
    bool isnull;
    int32_t pgarbor_ret_kind;
    void *fn_extra;
    NullableDatum args[FUNC_MAX_ARGS];
} FunctionCallInfoBaseData;

typedef FunctionCallInfoBaseData *FunctionCallInfo;
typedef Datum (*PGFunction)(FunctionCallInfo fcinfo);

#define PG_FUNCTION_INFO_V1(funcname)                                            \
    PG_EXPORT const Pg_finfo_record *pg_finfo_##funcname(void);                  \
    const Pg_finfo_record *pg_finfo_##funcname(void) {                           \
        static const Pg_finfo_record my_finfo = { 1 };                           \
        return &my_finfo;                                                        \
    }                                                                            \
    extern int no_such_variable

#define PG_FUNCTION_ARGS FunctionCallInfo fcinfo
#define PG_NARGS() (fcinfo->nargs)
#define PG_ARGISNULL(n)                                                          \
    (((n) < 0 || (n) >= fcinfo->nargs) ? true : fcinfo->args[(n)].isnull)

static inline const char *pgarbor_arg_cstring(FunctionCallInfo fcinfo, int n) {
    if (n < 0 || n >= fcinfo->nargs || fcinfo->args[n].isnull) {
        return NULL;
    }
    if (fcinfo->args[n].raw_text != NULL) {
        return fcinfo->args[n].raw_text;
    }
    return (const char *)(uintptr_t)fcinfo->args[n].value;
}

#define PG_GETARG_INT32(n) pgarbor_arg_int32(fcinfo, (n))
#define PG_GETARG_INT64(n) pgarbor_arg_int64(fcinfo, (n))
#define PG_GETARG_CSTRING(n) pgarbor_arg_cstring(fcinfo, (n))

#define PG_RETURN_INT32(x)                                                       \
    do {                                                                         \
        fcinfo->isnull = false;                                                  \
        fcinfo->pgarbor_ret_kind = PGARBOR_RET_INT32;                            \
        return (Datum)(uint32_t)(int32_t)(x);                                    \
    } while (0)

#define PG_RETURN_INT64(x)                                                       \
    do {                                                                         \
        fcinfo->isnull = false;                                                  \
        fcinfo->pgarbor_ret_kind = PGARBOR_RET_INT64;                            \
        return (Datum)(uint64_t)(int64_t)(x);                                    \
    } while (0)

#define PG_RETURN_CSTRING(x)                                                     \
    do {                                                                         \
        fcinfo->isnull = false;                                                  \
        fcinfo->pgarbor_ret_kind = PGARBOR_RET_CSTRING;                          \
        return (Datum)(uintptr_t)(const char *)(x);                              \
    } while (0)

#define PG_RETURN_NULL()                                                         \
    do {                                                                         \
        fcinfo->isnull = true;                                                   \
        fcinfo->pgarbor_ret_kind = PGARBOR_RET_NULL;                             \
        return (Datum)0;                                                         \
    } while (0)

/* -------------------------------------------------------------------------- */
/* Error reporting & PG_TRY / PG_CATCH / PG_END_TRY / PG_RE_THROW             */
/* -------------------------------------------------------------------------- */

#define DEBUG5  10
#define DEBUG4  11
#define DEBUG3  12
#define DEBUG2  13
#define DEBUG1  14
#define LOG     15
#define INFO    17
#define NOTICE  18
#define WARNING 19
#define ERROR   21
#define FATAL   22
#define PANIC   23

#define PGSIXBIT(ch) (((ch) - '0') & 0x3F)
#define PGUNSIXBIT(val) (((val) & 0x3F) + '0')
#define MAKE_SQLSTATE(ch1, ch2, ch3, ch4, ch5)                                   \
    (PGSIXBIT(ch1) + (PGSIXBIT(ch2) << 6) + (PGSIXBIT(ch3) << 12) +              \
     (PGSIXBIT(ch4) << 18) + (PGSIXBIT(ch5) << 24))

#define ERRCODE_SUCCESSFUL_COMPLETION      MAKE_SQLSTATE('0', '0', '0', '0', '0')
#define ERRCODE_FEATURE_NOT_SUPPORTED      MAKE_SQLSTATE('0', 'A', '0', '0', '0')
#define ERRCODE_DATA_EXCEPTION             MAKE_SQLSTATE('2', '2', '0', '0', '0')
#define ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE MAKE_SQLSTATE('2', '2', '0', '0', '3')
#define ERRCODE_INVALID_PARAMETER_VALUE    MAKE_SQLSTATE('2', '2', '0', '2', '3')
#define ERRCODE_INVALID_TEXT_REPRESENTATION MAKE_SQLSTATE('2', '2', 'P', '0', '2')
#define ERRCODE_OUT_OF_MEMORY              MAKE_SQLSTATE('5', '3', '2', '0', '0')
#define ERRCODE_INTERNAL_ERROR             MAKE_SQLSTATE('X', 'X', '0', '0', '0')

typedef struct ErrorData {
    int elevel;
    int sqlerrcode;
    char message[1024];
    char detail[1024];
    char hint[1024];
    bool has_detail;
    bool has_hint;
} ErrorData;

extern PG_EXPORT sigjmp_buf *PG_exception_stack;

PG_EXPORT void pgarbor_err_start(int elevel, const char *filename, int lineno, const char *funcname);
PG_EXPORT int errcode(int sqlerrcode);
PG_EXPORT int errmsg(const char *fmt, ...);
PG_EXPORT int errdetail(const char *fmt, ...);
PG_EXPORT int errhint(const char *fmt, ...);
PG_EXPORT void pgarbor_err_finish(void);
PG_EXPORT void pgarbor_re_throw(void);
PG_EXPORT const ErrorData *pgarbor_current_error_data(void);
PG_EXPORT ErrorData *CopyErrorData(void);
PG_EXPORT void FlushErrorState(void);
PG_EXPORT int pgarbor_err_depth(void);
PG_EXPORT void pgarbor_err_unwind(int depth);

#define ereport(elevel, ...)                                                     \
    do {                                                                         \
        pgarbor_err_start((elevel), __FILE__, __LINE__, __func__);               \
        (void)(__VA_ARGS__);                                                     \
        pgarbor_err_finish();                                                    \
    } while (0)

/*
 * NOTE: Do NOT execute return, break, continue, or goto out of a PG_TRY() or
 * PG_CATCH() block. Early exit leaves PG_exception_stack pointing at a popped
 * stack frame's sigjmp_buf (dangling pointer / undefined behavior on a later
 * ereport). Local variables modified inside PG_TRY() and read in or after
 * PG_CATCH() must be qualified with `volatile`.
 */
#define PG_TRY()                                                                 \
    do {                                                                         \
        sigjmp_buf *volatile _save_exception_stack = PG_exception_stack;         \
        int volatile _save_err_depth = pgarbor_err_depth();                      \
        sigjmp_buf _local_sigjmp_buf;                                            \
        if (sigsetjmp(_local_sigjmp_buf, 0) == 0) {                              \
            PG_exception_stack = &_local_sigjmp_buf

#define PG_CATCH()                                                               \
        } else {                                                                 \
            PG_exception_stack = _save_exception_stack;                          \
            {

#define PG_END_TRY()                                                             \
            }                                                                    \
        }                                                                        \
        PG_exception_stack = _save_exception_stack;                              \
        pgarbor_err_unwind(_save_err_depth);                                     \
    } while (0)

#define PG_RE_THROW() pgarbor_re_throw()

static inline int32_t pgarbor_arg_int32(FunctionCallInfo fcinfo, int n) {
    if (n < 0 || n >= fcinfo->nargs || fcinfo->args[n].isnull) {
        return 0;
    }
    if (fcinfo->args[n].raw_text != NULL) {
        const char *s = fcinfo->args[n].raw_text;
        if (s[0] == '\0') {
            ereport(ERROR, (errcode(ERRCODE_INVALID_TEXT_REPRESENTATION),
                            errmsg("invalid input syntax for type integer: \"\"")));
        }
        errno = 0;
        char *endptr = NULL;
        long val = strtol(s, &endptr, 10);
        if (endptr == s || *endptr != '\0') {
            ereport(ERROR, (errcode(ERRCODE_INVALID_TEXT_REPRESENTATION),
                            errmsg("invalid input syntax for type integer: \"%s\"", s)));
        }
        if (errno == ERANGE || val < INT32_MIN || val > INT32_MAX) {
            ereport(ERROR, (errcode(ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE),
                            errmsg("value \"%s\" is out of range for type integer", s)));
        }
        return (int32_t)val;
    }
    return (int32_t)(uint32_t)fcinfo->args[n].value;
}

static inline int64_t pgarbor_arg_int64(FunctionCallInfo fcinfo, int n) {
    if (n < 0 || n >= fcinfo->nargs || fcinfo->args[n].isnull) {
        return 0;
    }
    if (fcinfo->args[n].raw_text != NULL) {
        const char *s = fcinfo->args[n].raw_text;
        if (s[0] == '\0') {
            ereport(ERROR, (errcode(ERRCODE_INVALID_TEXT_REPRESENTATION),
                            errmsg("invalid input syntax for type bigint: \"\"")));
        }
        errno = 0;
        char *endptr = NULL;
        long long val = strtoll(s, &endptr, 10);
        if (endptr == s || *endptr != '\0') {
            ereport(ERROR, (errcode(ERRCODE_INVALID_TEXT_REPRESENTATION),
                            errmsg("invalid input syntax for type bigint: \"%s\"", s)));
        }
        if (errno == ERANGE || val < INT64_MIN || val > INT64_MAX) {
            ereport(ERROR, (errcode(ERRCODE_NUMERIC_VALUE_OUT_OF_RANGE),
                            errmsg("value \"%s\" is out of range for type bigint", s)));
        }
        return (int64_t)val;
    }
    return (int64_t)(uint64_t)fcinfo->args[n].value;
}

/* -------------------------------------------------------------------------- */
/* Per-call tracked MemoryContext arena                                       */
/* -------------------------------------------------------------------------- */

typedef struct MemoryContextData *MemoryContext;

extern PG_EXPORT MemoryContext TopMemoryContext;
extern PG_EXPORT MemoryContext CurrentMemoryContext;

#define MaxAllocSize ((size_t)0x3fffffffu)

static inline bool pgarbor_checked_mul(size_t a, size_t b, size_t *out) {
    if (a != 0 && b > SIZE_MAX / a) {
        return false;
    }
    *out = a * b;
    return true;
}

PG_EXPORT void *MemoryContextAlloc(MemoryContext ctx, size_t size);
PG_EXPORT void *MemoryContextAllocZero(MemoryContext ctx, size_t size);
PG_EXPORT void *palloc(size_t size);
PG_EXPORT void *palloc0(size_t size);
PG_EXPORT void *pgarbor_palloc_array(size_t count, size_t elem_size);
PG_EXPORT void *pgarbor_palloc0_array(size_t count, size_t elem_size);
PG_EXPORT void *repalloc(void *pointer, size_t size);
PG_EXPORT void pfree(void *pointer);
PG_EXPORT char *pstrdup(const char *in);
PG_EXPORT char *pnstrdup(const char *in, size_t len);

#define palloc_array(type, count) ((type *)pgarbor_palloc_array((count), sizeof(type)))
#define palloc0_array(type, count) ((type *)pgarbor_palloc0_array((count), sizeof(type)))

/* -------------------------------------------------------------------------- */
/* varlena / text helpers (endian-independent 4-byte LE header)               */
/* -------------------------------------------------------------------------- */

typedef struct varlena {
    char vl_len_[4];
    char vl_dat[];
} varlena;

typedef varlena text;

#define VARHDRSZ ((int32_t)sizeof(int32_t))

static inline void pgarbor_set_varsize(void *ptr, size_t len) {
    if (len > MaxAllocSize) {
        ereport(
            ERROR,
            (errcode(ERRCODE_OUT_OF_MEMORY),
             errmsg("varlena length %zu exceeds MaxAllocSize", len))
        );
    }
    uint32_t hdr = ((uint32_t)len) << 2;
    unsigned char b[4];
    b[0] = (unsigned char)(hdr & 0xFFu);
    b[1] = (unsigned char)((hdr >> 8) & 0xFFu);
    b[2] = (unsigned char)((hdr >> 16) & 0xFFu);
    b[3] = (unsigned char)((hdr >> 24) & 0xFFu);
    memcpy(ptr, b, sizeof(b));
}

static inline size_t pgarbor_varsize_any(const void *ptr) {
    unsigned char b[4] = { 0, 0, 0, 0 };
    memcpy(b, ptr, 1);
    if ((b[0] & 0x01u) != 0) {
        return (size_t)(b[0] >> 1);
    }
    memcpy(b, ptr, sizeof(b));
    uint32_t hdr = (uint32_t)b[0]
        | ((uint32_t)b[1] << 8)
        | ((uint32_t)b[2] << 16)
        | ((uint32_t)b[3] << 24);
    return (size_t)(hdr >> 2);
}

static inline size_t pgarbor_varsize_any_exhdr(const void *ptr) {
    unsigned char first = 0;
    memcpy(&first, ptr, 1);
    size_t total = pgarbor_varsize_any(ptr);
    size_t hdr_len = (first & 0x01u) != 0 ? 1u : (size_t)VARHDRSZ;
    return total > hdr_len ? total - hdr_len : 0;
}

static inline const char *pgarbor_vardata_any(const void *ptr) {
    unsigned char first = 0;
    memcpy(&first, ptr, 1);
    return (const char *)ptr + ((first & 0x01u) != 0 ? 1u : (size_t)VARHDRSZ);
}

#define SET_VARSIZE(PTR, len) pgarbor_set_varsize((PTR), (size_t)(len))
#define VARSIZE_ANY(PTR) pgarbor_varsize_any((PTR))
#define VARSIZE_ANY_EXHDR(PTR) pgarbor_varsize_any_exhdr((PTR))
#define VARDATA_ANY(PTR) pgarbor_vardata_any((PTR))
#define VARSIZE(PTR) pgarbor_varsize_any((PTR))
#define VARDATA(PTR) ((char *)(PTR) + VARHDRSZ)

PG_EXPORT text *cstring_to_text(const char *s);
PG_EXPORT text *cstring_to_text_with_len(const char *s, int len);
PG_EXPORT char *text_to_cstring(const text *t);

static inline text *pgarbor_arg_text(FunctionCallInfo fcinfo, int n) {
    if (n < 0 || n >= fcinfo->nargs || fcinfo->args[n].isnull) {
        return NULL;
    }
    if (fcinfo->args[n].raw_text != NULL) {
        return cstring_to_text(fcinfo->args[n].raw_text);
    }
    return (text *)(uintptr_t)fcinfo->args[n].value;
}

#define PG_GETARG_TEXT_PP(n) pgarbor_arg_text(fcinfo, (n))
#define PG_GETARG_TEXT_P(n) pgarbor_arg_text(fcinfo, (n))

#define PG_RETURN_TEXT_P(x)                                                      \
    do {                                                                         \
        fcinfo->isnull = false;                                                  \
        fcinfo->pgarbor_ret_kind = PGARBOR_RET_TEXT;                             \
        return (Datum)(uintptr_t)(const text *)(x);                              \
    } while (0)

/* -------------------------------------------------------------------------- */
/* Custom GUC registration stub                                               */
/* -------------------------------------------------------------------------- */

typedef enum GucContext {
    PGC_INTERNAL = 0,
    PGC_POSTMASTER = 1,
    PGC_SIGHUP = 2,
    PGC_SU_BACKEND = 3,
    PGC_BACKEND = 4,
    PGC_SUSET = 5,
    PGC_USERSET = 6,
} GucContext;

typedef bool (*GucStringCheckHook)(char **newval, void **extra, int source);
typedef void (*GucStringAssignHook)(const char *newval, void *extra);
typedef const char *(*GucShowHook)(void);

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
);

/* Exported host hook globals (monitored fail-closed after every _PG_init). */
extern PG_EXPORT void *ExecutorStart_hook;
extern PG_EXPORT void *ExecutorRun_hook;
extern PG_EXPORT void *planner_hook;
extern PG_EXPORT void *ProcessUtility_hook;

/* Exported host registration callbacks (rejected fail-closed with 0A000). */
PG_EXPORT void RegisterBackgroundWorker(const char *name);
PG_EXPORT void RequestAddinShmemSpace(size_t bytes);

/*
 * Execute a SQL statement back in the PGArbor engine session via IPC.
 * Returns 0 on success (setting *out_val to a malloc'd string or NULL for SQL NULL)
 * and non-zero on error (setting *out_err to a malloc'd message).
 */
PG_EXPORT int pgarbor_spi_execute(
    const char *sql,
    bool read_only,
    uint64_t count,
    char **out_val,
    char **out_err
);

#ifdef __cplusplus
}
#endif

#endif /* PGARBOR_PG18_ABI_H */
