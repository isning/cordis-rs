#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef uint32_t (*cordis_host_call_fn)(
    void *host_ctx,
    uint32_t op,
    const uint8_t *req_ptr,
    size_t req_len,
    uint8_t **out_ptr,
    size_t *out_len
);

typedef struct {
    cordis_host_call_fn host_call;
    void *user_data;
} CordisHostContext;

static volatile int g_fail_alloc = 0;

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT uint8_t *cordis_alloc(size_t len) {
    if (g_fail_alloc) return NULL;
    return (uint8_t *)malloc(len == 0 ? 1 : len);
}

CORDIS_TEST_EXPORT void cordis_free(uint8_t *ptr, size_t len) {
    (void)len;
    free(ptr);
}

CORDIS_TEST_EXPORT uint32_t cordis_service_dispatch(
    const uint8_t *svc_ptr,
    size_t svc_len,
    uint8_t codec,
    const uint8_t *req_ptr,
    size_t req_len,
    uint8_t **out_ptr,
    size_t *out_len
) {
    (void)svc_ptr;
    (void)svc_len;
    (void)codec;
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return 10;
    if (req_len > 0) memcpy(buf, req_ptr, req_len);
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

/* cfg_ptr format: [op_le_u32 (4B), fail_alloc (1B), payload...] */
CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    if (!cfg_ptr || cfg_len < 5) return 1;
    uint32_t op = (uint32_t)cfg_ptr[0]
        | ((uint32_t)cfg_ptr[1] << 8)
        | ((uint32_t)cfg_ptr[2] << 16)
        | ((uint32_t)cfg_ptr[3] << 24);
    g_fail_alloc = (cfg_ptr[4] != 0) ? 1 : 0;
    const uint8_t *req_ptr = cfg_len > 5 ? (cfg_ptr + 5) : NULL;
    size_t req_len = cfg_len - 5;

    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;
    uint32_t st = ctx->host_call(ctx->user_data, op, req_ptr, req_len, &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    g_fail_alloc = 0;
    return st;
}
