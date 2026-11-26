// One inline function used from two translation units: each object carries
// its own copy as a COMDAT, and a link has to keep one of them.
inline int add7(int x) { return x + 7; }
