/// One compiled function, unreferenced from the assembly entry. Its mere
/// presence with unwind records does not make `lld-link` name the guard
/// table and count fields -- measured, it only does that once the entry
/// itself lives in C-compiled code and calls reach the functions. Linked
/// here so the one-line warning the reference gives for this shape is
/// pinned for this linker too (段階 FIELD-1D).
int helper(int x) {
    int y = x + 1;
    return y * 2;
}

