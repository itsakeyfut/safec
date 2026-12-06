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

// Moved by an amount this check does not know, a value may name any pointer
// the storage holds, so it is asked at each; what `es` holds is another
// unit's, so only its type says it (#1435).
struct M {
    int a;
    const char *s;
};
extern struct M es;

void moved(int i) {
    pp = (char **)&es + i;
}

// A local's layout is asked as a static's is: `g` may write `**p`, and what
// the caller's copy holds is said by its type alone (#1435).
void a_parameter_handed(struct S s) {
    g((char **)&s);
}

// Asked at each pointer at every depth: an array of structs each holding
// a table is laid out once for the element, and none of its pointers is
// at the byte the cast names, so only a moved value's question reaches
// them (#1435).
struct Rows {
    int n;
    const char *t[2];
};
extern struct Rows rows[2];

void moved_into_a_table(int i) {
    pp = (char **)&rows + i;
}

// Handed to a function this check cannot read, which may write `**p`, it is
// asked at the levels it took where it was made, through a local or read
// back out of memory (#1435). Mutation: in `Allocations::value_levels`,
// answer the marks alone; both calls are silent.
extern struct S es2;

void handed_through_a_local(void) {
    char **p = (char **)&es2;
    g(p);
}

void handed_after_a_load(char ***q) {
    *q = (char **)&es2;
    g(*q);
}

// A `struct S *` reads a struct one dereference down, not a pointer, so its
// address handed on, kept, or copied whole asks nothing below it: nothing
// here writes what `sv.s` points at (#1435 review).
void use(struct S *);
struct S *kept;
static struct S other;

void the_struct_s_address_handed(void) {
    use(&sv);
}

void the_struct_s_address_kept(void) {
    kept = &sv;
}

void the_struct_copied_whole(void) {
    other = sv;
}
