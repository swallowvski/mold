// The other compiland of the pair: it calls `add` from `a.c`, so the link has
// two modules, each with its own source name and checksum (段階4-B-xxxv).
int add(int a, int b);

int answer(void) {
  return add(20, 22);
}
