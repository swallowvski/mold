// Built with -g by the test harness, so this object carries CodeView:
// `.debug$S` (with its relocations) and `.debug$T`. That is what the PDB
// tests read in 段階4-B-xx. The entry point is `answer`, so the image exits
// with the value it returns.
int answer(void) {
  int x = 42;
  return x;
}
