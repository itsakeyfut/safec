// A store is asked at what every reader of where it lands keeps `const`,
// whatever pointer it went through: `u.a` reads the literal as a writable
// `char *` however `u.b` was reached (#1433).
void g(void *);
void *memcpy(void *to, const void *from, unsigned long long n);

union U {
    char *a;
    const char *b;
};
static union U u;

void kept(void) {
    const char **pb = &u.b;
    *pb = "abc";
    g(u.a);
}

static void set(const char **pp) {
    if (pp) {
        *pp = "abc";
    }
}

void passed(void) {
    set(&u.b);
    g(u.a);
}

// Where every reader keeps `const`, nothing is asked.
union AllConst {
    const char *a;
    const char *b;
};
static union AllConst all_const;

void every_reader_const(void) {
    const char **pb = &all_const.b;
    *pb = "abc";
    set(&all_const.b);
}

// A library copy lands where the destination's readers say, as a store
// does: into a `const char *` it is no write, and into a `char *` it is
// (#1446).
const char *CG;
char *G;

void copied_into_a_const_pointer(void) {
    char *s = "ab";
    memcpy(&CG, &s, sizeof s);
}

void copied_into_a_writable_pointer(void) {
    const char *s = "ab";
    memcpy(&G, &s, sizeof s);
}

// A parameter whose `*pp` is itself `const` stores nothing through it.
static const char *peek(const char *const *pp) {
    return pp ? *pp : 0;
}

void handed_to_a_reader(void) {
    peek(&u.b);
}

// A copy that may cover any of a union's pointers is asked at what all of
// them keep, which here is nothing.
void copied_into_a_union(void) {
    const char *s = "ab";
    memcpy(&u, &s, sizeof s);
}
