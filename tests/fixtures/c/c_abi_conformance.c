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

typedef void (*gate_hook_fn)(void);
static volatile gate_hook_fn g_dispatch_hook = NULL;
static volatile uint32_t g_activations = 0;

#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif

CORDIS_TEST_EXPORT void cordis_set_dispatch_hook(gate_hook_fn fn) {
    g_dispatch_hook = fn;
}

CORDIS_TEST_EXPORT uint32_t cordis_activation_count(void) {
    return g_activations;
}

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
    if (req_ptr && req_len >= 9 && memcmp(req_ptr, "\"status:", 8) == 0) {
        uint32_t code = 0;
        for (size_t i = 8; i < req_len && req_ptr[i] >= '0' && req_ptr[i] <= '9'; ++i) {
            code = code * 10 + (uint32_t)(req_ptr[i] - '0');
        }
        if (code != 0) {
            return code;
        }
        const char *ok_json = "\"ok\"";
        size_t n = strlen(ok_json);
        uint8_t *buf = cordis_alloc(n);
        if (!buf) return 9;
        memcpy(buf, ok_json, n);
        *out_ptr = buf;
        *out_len = n;
        return 0;
    }
    if (req_ptr && req_len == 16 && memcmp(req_ptr, "\"fault:oversize\"", 16) == 0) {
        uint8_t *buf = cordis_alloc(8);
        if (!buf) return 9;
        memset(buf, 'X', 8);
        *out_ptr = buf;
        *out_len = 20000000;
        return 0;
    }
    if (req_ptr && req_len == 16 && memcmp(req_ptr, "\"fault:null_ptr\"", 16) == 0) {
        *out_ptr = NULL;
        *out_len = 8;
        return 0;
    }
    if (req_ptr && req_len == 6 && memcmp(req_ptr, "\"park\"", 6) == 0) {
        gate_hook_fn hook = g_dispatch_hook;
        if (hook) hook();
    }
    uint8_t *buf = cordis_alloc(req_len);
    if (!buf) return 9;
    if (req_len > 0) memcpy(buf, req_ptr, req_len);
    *out_ptr = buf;
    *out_len = req_len;
    return 0;
}

CORDIS_TEST_EXPORT uint32_t cordis_plugin_entry(void *raw_ctx, const uint8_t *cfg_ptr, size_t cfg_len) {
    CordisHostContext *ctx = (CordisHostContext *)raw_ctx;
    uint8_t *out_ptr = NULL;
    size_t out_len = 0;

    if (!cfg_ptr || cfg_len == 0 || cfg_ptr[0] == 0) {
        g_activations += 1;
        const char *req = "{\"service\":\"c.conf.svc\",\"codecs\":[\"cbor\",\"json\"]}";
        uint32_t st = ctx->host_call(
            ctx->user_data, 1, (const uint8_t *)req, strlen(req), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    if (cfg_ptr[0] == 1) {
        if (cfg_len < 5) return 1;
        uint32_t op = (uint32_t)cfg_ptr[1]
            | ((uint32_t)cfg_ptr[2] << 8)
            | ((uint32_t)cfg_ptr[3] << 16)
            | ((uint32_t)cfg_ptr[4] << 24);
        const uint8_t *p = cfg_len > 5 ? (cfg_ptr + 5) : NULL;
        size_t n = cfg_len - 5;
        uint32_t st = ctx->host_call(ctx->user_data, op, p, n, &out_ptr, &out_len);
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    if (cfg_ptr[0] == 2) {
        const char *ev = "{\"event\":\"c.conf.ev\",\"payload\":{\"ok\":true}}";
        uint32_t st = ctx->host_call(
            ctx->user_data, 3, (const uint8_t *)ev, strlen(ev), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        if (st != 0) return st;
        out_ptr = NULL;
        out_len = 0;
        const char *msg = "c-abi-log-canary";
        st = ctx->host_call(
            ctx->user_data, 5, (const uint8_t *)msg, strlen(msg), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    if (cfg_ptr[0] == 3) {
        gate_hook_fn hook = g_dispatch_hook;
        if (hook) hook();
        const char *req = "{\"service\":\"c.conf.late\",\"codecs\":[\"json\"]}";
        uint32_t st = ctx->host_call(
            ctx->user_data, 1, (const uint8_t *)req, strlen(req), &out_ptr, &out_len
        );
        if (out_ptr) cordis_free(out_ptr, out_len);
        return st;
    }
    return 1;
}
