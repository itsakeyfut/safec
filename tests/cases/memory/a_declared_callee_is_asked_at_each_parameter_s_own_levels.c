// A function this unit only declares is asked at the levels each of its
// own parameters declares: neither call hands `q`'s literal to a reader
// that may write it. The levels once went one parameter early past a
// struct result's hidden pointer, and were taken from the declaration in
// hand rather than the standing prototype, so both were SC0417 (#1448's
// review).
struct S {
    int a;
    int b;
};
struct S returns_a_struct(const char **qq);
void unprototyped();
void unprototyped(const char **qq);

int through_a_struct_result(void) {
    const char *q = "def";
    struct S s = returns_a_struct(&q);
    return s.a;
}

int through_a_later_prototype(void) {
    const char *q = "def";
    unprototyped(&q);
    return 0;
}
