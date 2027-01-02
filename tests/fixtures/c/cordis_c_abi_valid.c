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

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT uint8_t *cordis_alloc(size_t len) {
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
    if (req_len > 0) {
        memcpy(buf, req_ptr, req_len);
    }
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    (void)cfg_ptr;
    (void)cfg_len;
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;

    const char *provide_req = "{\"service\":\"c.echo\",\"codecs\":[\"cbor\",\"json\"]}";
    uint32_t st = ctx->host_call(
        ctx->user_data, 1, (const uint8_t *)provide_req, strlen(provide_req), &out_ptr, &out_len
    );
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (st != 0) return st;

    const char *call_req = "{\"service\":\"rust.host.math\",\"method\":\"add\",\"payload\":{\"a\":19,\"b\":23}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(
        ctx->user_data, 2, (const uint8_t *)call_req, strlen(call_req), &out_ptr, &out_len
    );
    if (st != 0) return st;
    int ok = 0;
    if (out_ptr != NULL && out_len >= 2) {
        for (size_t i = 0; i + 1 < out_len; ++i) {
            if (out_ptr[i] == '4' && out_ptr[i + 1] == '2') { ok = 1; break; }
        }
    }
    if (out_ptr) cordis_free(out_ptr, out_len);
    if (!ok) return 10;

    const char *emit_req = "{\"event\":\"c.started\",\"payload\":{\"from\":\"c-so\",\"sum\":42}}";
    out_ptr = NULL; out_len = 0;
    st = ctx->host_call(
        ctx->user_data, 3, (const uint8_t *)emit_req, strlen(emit_req), &out_ptr, &out_len
    );
    if (out_ptr) cordis_free(out_ptr, out_len);
    return st;
}
