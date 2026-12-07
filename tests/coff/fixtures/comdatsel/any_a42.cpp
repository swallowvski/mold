// One of a mismatched pair: the same inline function compiled into two
// translation units, which is what leaves a COMDAT with selection "pick any"
// (2) behind, together with the associative unwind sections (5).
extern "C" inline int shared(void) { return 42; }

// A use in this translation unit, so the definition is emitted at all.
extern "C" int shared_user_a(void) { return shared(); }
