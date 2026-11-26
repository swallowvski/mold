// The C runtime, asked for by name: allocation and release. A missing or
// wrongly linked CRT shows up here as an unresolved name or a crash.
#include <stdlib.h>

extern "C" int work(void) {
    void *first = malloc(8);
    if (!first)
        return 7;
    free(first);
    void *second = malloc(16);
    int ok = (second != 0);
    free(second);
    return ok ? 42 : 9;
}