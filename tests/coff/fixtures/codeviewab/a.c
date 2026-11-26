// One of two compilands sharing a source-naming problem: each brings its own
// file names and checksums, and both have to resolve through the single
// `/names` table the PDB holds (段階4-B-xxxv).
int add(int a, int b) {
  return a + b;
}
