#ifdef _WIN32
#define CORDIS_TEST_EXPORT __declspec(dllexport)
#else
#define CORDIS_TEST_EXPORT
#endif
CORDIS_TEST_EXPORT void cordis_stabby_plugin_entry(void) {}
