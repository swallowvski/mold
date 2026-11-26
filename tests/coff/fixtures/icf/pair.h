// Two inline functions with different names and one body. COMDAT selection
// cannot fold them -- they carry different keys -- so a single copy in the
// image means `/OPT:ICF` did it (measurements behind ??4-ICF1).
inline int twin() { return 42; }
inline int mirror() { return 42; }
