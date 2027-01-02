#include <stdint.h>
#include <stddef.h>
#include <stdlib.h>
#include <string.h>

typedef int32_t (*cordis_host_call_fn)(
    void *host_ctx, uint32_t op, const uint8_t *req_ptr, size_t req_len,
    uint8_t **out_ptr, size_t *out_len
);
typedef struct { cordis_host_call_fn host_call; void *user_data; } CordisHostContext;

#ifdef _WIN32
#define CORDIS_EXPORT __declspec(dllexport)
#else
#define CORDIS_EXPORT
#endif

CORDIS_EXPORT uint8_t *cordis_alloc(size_t len) { return (uint8_t *)malloc(len == 0 ? 1 : len); }
CORDIS_EXPORT void cordis_free(uint8_t *ptr, size_t len) { (void)len; free(ptr); }

CORDIS_EXPORT int32_t cordis_service_dispatch(
    const uint8_t *svc_ptr, size_t svc_len, uint8_t codec,
    const uint8_t *req_ptr, size_t req_len, uint8_t **out_ptr, size_t *out_len
) {
    (void)svc_ptr; (void)svc_len; (void)codec; (void)req_ptr; (void)req_len;
    const char *reply = "{\"version\":\"v2\"}";
    size_t len = strlen(reply);
    uint8_t *buf = cordis_alloc(len);
    if (!buf) return -4;
    memcpy(buf, reply, len);
    *out_ptr = buf;
    *out_len = len;
    return 0;
}

CORDIS_EXPORT int32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr; (void)cfg_len;
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL; size_t out_len = 0;
    const char *p = "{\"service\":\"live.so.svc\",\"codecs\":[\"json\",\"cbor\"]}";
    int32_t st = ctx->host_call(ctx->user_data, 1, (const uint8_t *)p, strlen(p), &out_ptr, &out_len);
    if (out_ptr) cordis_free(out_ptr, out_len);
    return st;
}
