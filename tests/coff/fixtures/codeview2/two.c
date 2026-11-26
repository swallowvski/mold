// Two functions, so the module's symbol records hold a public procedure and a
// local one: the PDB has to name both, and the line information and the source
// checksum have to survive the move into it (段階4-B-xxxv). The entry point is
// `answer`, so the image exits with the value it returns.
int twice(int n) {
  return n + n;
}

int answer(void) {
  return twice(21);
}
