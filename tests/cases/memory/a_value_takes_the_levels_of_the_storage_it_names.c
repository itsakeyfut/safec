// A struct's address converted to its first member's pointer type names
// the struct, whose first pointer is read at the levels its member's type
// says, so a store of it where another unit may write through it is asked
// as one of `&sv.s` is (#1435). Where the member points at nothing
// `const`, nothing is asked.
struct S {
    const char *s;
    int a;
};
static struct S sv = {"x", 1};
char **pp;

void in_a_function(void) {
    pp = (char **)&sv;
}

char **in_an_initializer = (char **)&sv;

void through_the_member(void) {
    pp = (char **)&sv.s;
}

struct T {
    char *s;
    int a;
};
static struct T tv;

void not_const(void) {
    pp = (char **)&tv;
}

// A union's pointer read as `char *` keeps what every reader of it keeps,
// not what its `const char *` reader does: it holds a writable buffer, and
// a store of a literal into it would have been asked at that least reader
// where it was stored (#1435).
void g(void *);
union U {
    char *a;
    const char *b;
};
static union U u;
static char buf[4];

void read_through_a_union(void) {
    u.a = buf;
    g(u.a);
}

// At an index this check does not know, a value may name any pointer the
// storage holds, so it is asked at each (#1435).
static struct S svs[2] = {{"x", 1}, {"y", 2}};

void at_an_index(int i) {
    pp = (char **)&svs[i];
}

// A local's layout is asked as a static's is: `g` may write `**p`, which is
// the literal `ls.s` holds (#1435).
void a_local_handed(void) {
    struct S ls = {"x", 1};
    g((char **)&ls);
}
