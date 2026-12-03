// `const` on a typedef'd array qualifies its elements (C17 6.7.3 p10), so
// a write through a cast that drops it is undefined (6.7.3 p6) as it is
// for the array spelled out (#1414).
typedef char B[8];
typedef char *P[2];

int through_a_typedef(void) {
    const B b;
    ((char *)b)[0] = 120;
    return b[0];
}

int spelled_out(void) {
    const char b[8];
    ((char *)b)[0] = 120;
    return b[0];
}

int a_typedef_d_table_of_pointers(void) {
    const P q;
    ((char **)q)[0] = 0;
    return 0;
}

// A parameter of the type is a pointer to `const` (C17 6.7.6.3 p7), so a
// write through it is asked, and a call handing such an array to one is
// no write (#1414 review).
void a_parameter(const B p) {
    if (p) {
        ((char *)p)[0] = 1;
    }
}

int reads(const B p);

int handed_to_a_reader(void) {
    const B b = "x";
    reads(b);
    return 0;
}
