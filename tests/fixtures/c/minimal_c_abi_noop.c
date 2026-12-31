#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#ifdef _WIN32
#define CORDIS_EXPORT __declspec(dllexport)
#else
#define CORDIS_EXPORT
#endif
CORDIS_EXPORT uint8_t *cordis_alloc(size_t size) { return (uint8_t *)malloc(size ? size : 1); }
CORDIS_EXPORT void cordis_free(uint8_t *ptr, size_t size) { (void)size; free(ptr); }
CORDIS_EXPORT int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)raw_ctx; (void)cfg_ptr; (void)cfg_len;
    return 0;
}
