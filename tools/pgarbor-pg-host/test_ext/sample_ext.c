/* Sample PG 18.7-compatible test extension for pgarbor-pg-host E2E verification. */
#include "../pg18_abi.h"

#include <ctype.h>
#include <stdio.h>
#include <string.h>

PG_MODULE_MAGIC;

PG_FUNCTION_INFO_V1(add_ints);
PG_EXPORT Datum add_ints(PG_FUNCTION_ARGS) {
    if (PG_NARGS() != 2 || PG_ARGISNULL(0) || PG_ARGISNULL(1)) {
        PG_RETURN_NULL();
    }
    int32_t a = PG_GETARG_INT32(0);
    int32_t b = PG_GETARG_INT32(1);
    PG_RETURN_INT32(a + b);
}

PG_FUNCTION_INFO_V1(echo_upper);
PG_EXPORT Datum echo_upper(PG_FUNCTION_ARGS) {
    static char out_buf[4096];
    if (PG_NARGS() != 1 || PG_ARGISNULL(0)) {
        PG_RETURN_NULL();
    }
    const char *in = PG_GETARG_CSTRING(0);
    size_t i = 0;
    while (in[i] != '\0' && i + 1 < sizeof(out_buf)) {
        out_buf[i] = (char)toupper((unsigned char)in[i]);
        i++;
    }
    out_buf[i] = '\0';
    PG_RETURN_CSTRING(out_buf);
}

PG_FUNCTION_INFO_V1(spi_eval);
PG_EXPORT Datum spi_eval(PG_FUNCTION_ARGS) {
    static char out_buf[4096];
    if (PG_NARGS() != 1 || PG_ARGISNULL(0)) {
        PG_RETURN_NULL();
    }
    const char *sql = PG_GETARG_CSTRING(0);
    char *val = NULL;
    char *err = NULL;
    int rc = pgarbor_spi_execute(sql, true, 1, &val, &err);
    if (rc != 0) {
        snprintf(out_buf, sizeof(out_buf), "ERR:%s", err != NULL ? err : "unknown");
        free(val);
        free(err);
        PG_RETURN_CSTRING(out_buf);
    }
    if (val == NULL) {
        free(err);
        PG_RETURN_NULL();
    }
    snprintf(out_buf, sizeof(out_buf), "%s", val);
    free(val);
    free(err);
    PG_RETURN_CSTRING(out_buf);
}
