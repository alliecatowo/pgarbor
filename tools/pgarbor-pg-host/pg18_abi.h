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

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>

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

static inline int32_t pgarbor_arg_int32(FunctionCallInfo fcinfo, int n) {
    if (n < 0 || n >= fcinfo->nargs || fcinfo->args[n].isnull) {
        return 0;
    }
    if (fcinfo->args[n].raw_text != NULL) {
        return (int32_t)strtol(fcinfo->args[n].raw_text, NULL, 10);
    }
    return (int32_t)(uint32_t)fcinfo->args[n].value;
}

static inline int64_t pgarbor_arg_int64(FunctionCallInfo fcinfo, int n) {
    if (n < 0 || n >= fcinfo->nargs || fcinfo->args[n].isnull) {
        return 0;
    }
    if (fcinfo->args[n].raw_text != NULL) {
        return (int64_t)strtoll(fcinfo->args[n].raw_text, NULL, 10);
    }
    return (int64_t)(uint64_t)fcinfo->args[n].value;
}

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
