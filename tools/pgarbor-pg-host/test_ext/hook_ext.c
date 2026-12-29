/* Test extension that installs planner_hook in _PG_init — must fail closed (0A000). */
#include "../pg18_abi.h"

PG_MODULE_MAGIC;

static void dummy_hook(void) {}

PG_EXPORT void _PG_init(void) {
    planner_hook = (void *)dummy_hook;
}
