#include <stdint.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t (*host_call_fn)(void*, uint32_t, const uint8_t*, size_t, uint8_t**, size_t*);
typedef struct { host_call_fn host_call; void* user_data; } host_ctx_t;

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT uint8_t* cordis_alloc(size_t size) { return (uint8_t*)malloc(size ? size : 1); }
CORDIS_TEST_EXPORT void cordis_free(uint8_t* ptr, size_t size) { (void)size; free(ptr); }

CORDIS_TEST_EXPORT uint32_t cordis_service_dispatch(
    const uint8_t* svc_ptr, size_t svc_len, uint8_t codec,
    const uint8_t* req_ptr, size_t req_len, uint8_t** resp_ptr, size_t* resp_len
) {
    (void)svc_ptr; (void)svc_len; (void)codec;
    uint8_t mode = (req_len > 0 && req_ptr) ? req_ptr[0] : 0;
    if (mode == 'E') return 3;
    if (mode == 'N') { *resp_ptr = NULL; *resp_len = 4; return 0; }
    if (mode == 'O') { *resp_ptr = (uint8_t*)malloc(1); *resp_len = 70000000ULL; return 0; }
    if (mode == 'Z') { *resp_ptr = (uint8_t*)malloc(1); *resp_len = 0; return 0; }
    uint8_t* out = (uint8_t*)malloc(2);
    out[0] = '{'; out[1] = '}';
    *resp_ptr = out;
    *resp_len = 2;
    return 0;
}

CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void* raw_ctx, const uint8_t* cfg, size_t cfg_len) {
    (void)cfg; (void)cfg_len;
    host_ctx_t* ctx = (host_ctx_t*)raw_ctx;
    const char* reg = "{\"service\":\"c.abi.plugin.modes\",\"codecs\":[\"json\"]}";
    uint8_t* out = NULL; size_t out_len = 0;
    uint32_t rc = ctx->host_call(ctx->user_data, 1u, (const uint8_t*)reg, strlen(reg), &out, &out_len);
    if (out) free(out);
    return rc;
}
