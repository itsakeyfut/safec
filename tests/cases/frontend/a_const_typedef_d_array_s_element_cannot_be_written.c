// `const` on a typedef'd array qualifies its elements (C17 6.7.3 p10), so
// each is no modifiable lvalue (6.3.2.1 p1) and an assignment to one breaks
// 6.5.16 p2's constraint, as it does for the array spelled out (#1414
// review). A pointer to its first element is a pointer to `const`.
typedef char B[8];

int local(void) {
    const B cb = {3};
    cb[0] = 1;
    return cb[0];
}

void parameter(const B p) {
    p[0] = 1;
}

char *drops_const(void) {
    static const B s = {1};
    char *q = s;
    return q;
}
