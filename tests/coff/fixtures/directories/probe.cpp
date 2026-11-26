// Two plain functions, no exceptions and no CRT, so the only thing of
// interest is the unwind data the compiler emits for every x64 function:
// `.pdata` and `.xdata`, which the image's exception directory has to name.
// `extern "C"` keeps the name readable for the assembly that calls it.
extern "C" int twice(int x);

int twice(int x) {
    return x + x;
}