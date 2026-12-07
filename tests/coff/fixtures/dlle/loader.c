/*
 * The check a proc-macro loader performs: open the library that sits beside
 * this program, find the names it promises, read the exported variable and
 * call the exported function. The exit code is what the test asserts --
 * zero means the export table answered everything.
 */
#include <windows.h>

int main(void) {
    HMODULE library = LoadLibraryA("t.dll");
    if (library == NULL) return 1;
    int *number = (int *)GetProcAddress(library, "datum");
    int (*answer)(void) = (int (*)(void))GetProcAddress(library, "answer");
    if (number == NULL || answer == NULL) return 2;
    if (*number != 7) return 3;
    if (answer() != 42) return 4;
    return 0;
}
