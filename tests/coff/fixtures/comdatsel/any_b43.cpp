// The other half of the pair: same name, same length, different body.
extern "C" inline int shared(void) { return 43; }

extern "C" int shared_user_b(void) { return shared(); }
