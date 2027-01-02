#include <pthread.h>
int reg_key(void) { pthread_key_t k; return pthread_key_create(&k, 0); }
