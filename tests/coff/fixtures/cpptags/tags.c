struct Point { int x; int y; };
enum Color { RED = 1, GREEN = 2 };
union Value { int i; float f; };
struct Rect { struct Point tl; struct Point br; };
struct Point;
int rect_area(struct Rect *r) { return (r->br.x - r->tl.x) * (r->br.y - r->tl.y); }
int answer(void) { struct Rect r; r.tl.x = 0; r.tl.y = 0; r.br.x = 6; r.br.y = 7; return rect_area(&r) + RED; }
