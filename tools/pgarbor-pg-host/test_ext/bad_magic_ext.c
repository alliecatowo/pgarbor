/* Test extension with PG 17 magic block — must be rejected by HostClient::load. */
#define PG_VERSION_NUM 170000
#include "../pg18_abi.h"

PG_MODULE_MAGIC;
