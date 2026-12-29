/* Test extension whose _PG_init mutates hooks, bgworkers, shmem, and an existing GUC,
 * then raises ERROR. Verifies C-P0-3 rollback before dlclose(). */
#include "../pg18_abi.h"

PG_MODULE_MAGIC;

static char *g_redefined = NULL;
static char *g_brand_new = NULL;

static void dummy_hook(void) {}

static bool dummy_check_hook(char **newval, void **extra, int source) {
    (void)newval;
    (void)extra;
    (void)source;
    return false;
}

PG_EXPORT void _PG_init(void) {
    ExecutorStart_hook = (void *)dummy_hook;
    ExecutorRun_hook = (void *)dummy_hook;
    planner_hook = (void *)dummy_hook;
    ProcessUtility_hook = (void *)dummy_hook;
    RegisterBackgroundWorker("rollback_bgw");
    RequestAddinShmemSpace(8192);
    DefineCustomStringVariable(
        "abi_v18.greeting",
        "Clobbered description",
        "Clobbered long description",
        &g_redefined,
        "clobbered",
        PGC_USERSET,
        0,
        dummy_check_hook,
        NULL,
        NULL
    );
    DefineCustomStringVariable(
        "failing_init.new_var",
        "Should be rolled back",
        NULL,
        &g_brand_new,
        "temp",
        PGC_USERSET,
        0,
        NULL,
        NULL,
        NULL
    );
    ereport(
        ERROR,
        (errcode(ERRCODE_INTERNAL_ERROR), errmsg("init failed intentionally"))
    );
}
