use super::*;
use crate::lexer::lex;
use crate::parser::parse;
use crate::preprocessor::preprocess;
use crate::sema::resolve;
use crate::types::check;

/// The assignments in a block, in order, with the storage markers dropped.
///
/// Most of these tests are about what a program computes, and a marker is
/// not that. The ones that are about markers read `block.elements`
/// directly, which is the only way to see both.
fn assigns(block: &Block) -> Vec<&Operation> {
    block
        .elements
        .iter()
        .filter_map(|element| match element {
            Element::Assign(operation) => Some(operation),
            Element::Evaluate { .. }
            | Element::Sequenced { .. }
            | Element::ArgumentsEvaluated { .. }
            | Element::UnsequencedAccess { .. }
            | Element::StorageLive { .. }
            | Element::StorageDead { .. } => None,
        })
        .collect()
}

/// One program, lowered, and whatever was said about it on the way.
struct Lowered {
    unit: TranslationUnit,
    diagnostics: DiagnosticSink,
    sources: SourceMap,
}

/// Lower a program the way the driver would, gate and all.
///
/// The gate matters: `lower` is written for a tree nothing reported about,
/// so a test that fed it a broken one would be testing a case the compiler
/// does not produce. What is asserted below about a refusal is therefore
/// always about a program the frontend accepted in silence.
fn lowered(text: &str) -> Lowered {
    compiled(text, true)
}

/// The same, for a program the frontend has already reported about.
///
/// The driver does not lower such a tree: `driver.rs::analysed` stops at a
/// type error. What is asserted through here is the lowering's own defence
/// for when that gate is open, that a constant `types.rs` could not read
/// gains nothing from this stage beyond what was already said.
fn lowered_after_a_report(text: &str) -> Lowered {
    compiled(text, false)
}

/// Both of the above. `must_check` is the gate, and it is a parameter
/// rather than two copies of the pipeline.
fn compiled(text: &str, must_check: bool) -> Lowered {
    let mut sources = SourceMap::new();
    let file = sources.add_virtual("t.c", text);
    let mut diagnostics = DiagnosticSink::new();

    let tokens = lex(file, sources.file(file), &mut diagnostics);
    let tokens = preprocess(
        file,
        &tokens,
        safec_ir::target::Target::from_triple("x86_64-unknown-linux-gnu").expect("a known triple"),
        &[],
        &mut sources,
        &mut diagnostics,
    );
    let mut ast = parse(&tokens, &sources, &mut diagnostics);
    assert!(!diagnostics.has_errors(), "the input did not parse");

    let resolution = resolve(&sources, &ast, false, &mut diagnostics);
    // A target this test suite does not otherwise care about: what a
    // program lowers to does not turn on the machine, and the one test
    // that is about the machine names its own. It reaches the type check
    // as well now, because the range of `int` is what says whether a
    // constant has a type.
    let target = Target::from_triple("x86_64-pc-windows-msvc").expect("a known triple");
    let types = check(&sources, &mut ast, &resolution, target, &mut diagnostics);
    assert!(
        !must_check || !diagnostics.has_errors(),
        "the input did not check"
    );

    let unit = lower(
        &sources,
        &ast,
        &resolution,
        &types,
        target,
        false,
        &mut diagnostics,
    );
    Lowered {
        unit,
        diagnostics,
        sources,
    }
}

/// The codes of everything reported, in order.
fn codes(lowered: &Lowered) -> Vec<String> {
    lowered
        .diagnostics
        .diagnostics()
        .iter()
        .filter_map(|diagnostic| diagnostic.code().map(|code| code.as_str().to_owned()))
        .collect()
}

/// The function that name belongs to.
fn function<'a>(lowered: &'a Lowered, name: &str) -> &'a Function {
    let id = lowered
        .unit
        .functions()
        .find(|id| lowered.sources.snippet(lowered.unit.function(*id).name) == name)
        .expect("a function of that name");
    lowered.unit.function(id)
}

/// Which blocks each block can reach, in order.
fn edges(function: &Function) -> Vec<Vec<usize>> {
    function
        .blocks()
        .map(|block| {
            let mut successors = Vec::new();
            block.terminator.successors(&mut successors);
            successors.iter().map(|block| block.index()).collect()
        })
        .collect()
}

/// Every storage marker in a function, as `(kind, local)` in order.
fn markers(function: &Function) -> Vec<(&'static str, usize)> {
    function
        .blocks()
        .flat_map(|block| block.elements.iter())
        .filter_map(|element| match element {
            Element::Assign(_)
            | Element::Evaluate { .. }
            | Element::Sequenced { .. }
            | Element::ArgumentsEvaluated { .. }
            | Element::UnsequencedAccess { .. } => None,
            Element::StorageLive { local, origin: _ }
            | Element::StorageDead { local, origin: _ } => Some((element.name(), local.index())),
        })
        .collect()
}

/// Where every element sits, as a kind per element, function-wide.
///
/// Kinds and not spans, because what these tests are about is what falls
/// between what. A span would say the same thing in a form that moves
/// whenever a word in the program does.
fn kinds(function: &Function) -> Vec<&'static str> {
    function
        .blocks()
        .flat_map(|block| block.elements.iter().map(Element::name))
        .collect()
}

/// A comma at the top of a full expression is a sequence point.
///
/// C17 6.5.17 p2 puts one between its operands, and nothing encloses this
/// one, so the free on the left happens before the write on the right and
/// the IR says so. A check reading it may prove a use after free here.
///
/// Mutation: make `sequences` answer `false` for `Expr::Comma`. The marker
/// moves to the end of the statement, after the write, and this fails on
/// the order.
#[test]
fn a_comma_at_the_top_of_a_full_expression_is_a_sequence_point() {
    let lowered = lowered(
        "void *malloc(int n);\nvoid free(void *p);\n\nint f(void) {\n    int *p = malloc(4);\n    free(p), *p = 42;\n    return 0;\n}\n",
    );
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let blocks: Vec<_> = f.blocks().collect();

    // The free ends its block, so the comma's own sequence point is the
    // first thing in the next one and the write follows it.
    let Terminator::Call { .. } = &blocks[1].terminator else {
        panic!("{:?}", blocks[1].terminator);
    };
    assert_eq!(blocks[2].elements[0].name(), "Sequenced");
}

/// A comma inside an operand C leaves unsequenced is not one.
///
/// `*p + (free(p), 0)` has a comma, and 6.5.17 p2 does sequence the free
/// before the `0`. It does not sequence it against the read of `*p`, which
/// is the other operand of the `+` and which 6.5 p3 leaves unordered
/// against both. Recording it would tell a check the free happens first,
/// and the check would prove a use after free in a program C defines under
/// one of the orders it allows.
///
/// **This is the direction that matters.** The mutation below does not
/// make the compiler quieter; it makes it certain about something C has
/// not decided.
///
/// Mutation: drop the `if self.top_level` guard in `Lowering::discard`.
/// A `Sequenced` appears between the call and the addition that reads
/// `*p`, and this fails on the first kind in that block.
#[test]
fn a_comma_inside_an_unsequenced_operand_is_not_one() {
    let lowered = lowered(
        "void *malloc(int n);\nvoid free(void *p);\n\nint f(void) {\n    int *p = malloc(4);\n    int x = *p + (free(p), 0);\n    return x;\n}\n",
    );
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let blocks: Vec<_> = f.blocks().collect();

    let Terminator::Call { .. } = &blocks[1].terminator else {
        panic!("{:?}", blocks[1].terminator);
    };
    // The addition that reads `*p`, with nothing between it and the free.
    assert_eq!(blocks[2].elements[0].name(), "Operation");
    // And the statement's own end is still recorded, after both.
    assert!(kinds(f).contains(&"Sequenced"), "{:?}", kinds(f));
}

/// Two programs that differ in one pair of braces are two IRs.
///
/// This is the whole point of the markers. Before them the two below were
/// byte for byte the same artifact, so an analysis handed either had the
/// same material and had to answer both the same way: silent about the
/// dangling one, or wrong about the other. ADR-0012 has the argument.
///
/// Mutation: delete the `StorageDead` loop from the `Compound` arm. The two
/// differ only in `StorageLive` then, and the assertion that the flat
/// program has no markers at all still holds, so this fails on the first
/// comparison. Mutation: delete both loops, and the two are equal again.
#[test]
fn the_same_program_in_a_nested_scope_is_not_the_same_ir() {
    let nested = lowered("int g(void) { int *p; { int x; x = 42; p = &x; } return *p; }\n");
    let flat = lowered("int g(void) { int *p; int x; x = 42; p = &x; return *p; }\n");

    let (nested, flat) = (function(&nested, "g"), function(&flat, "g"));

    // The same locals in the same order, so the difference is not that one
    // program declares something the other does not.
    assert_eq!(nested.locals().len(), flat.locals().len());

    let marked = markers(nested);
    let [(opens, live), (closes, dead)] = marked[..] else {
        panic!("one pair, and nothing else: {marked:?}");
    };
    assert_eq!((opens, closes), ("StorageLive", "StorageDead"));
    assert_eq!(live, dead, "one local, opened and closed");

    assert_eq!(markers(flat), [], "the flat program has nothing to say");
}

/// A local the function itself declares gets no marker.
///
/// Its storage is the frame's, which every consumer already models: the
/// interpreter pops the frame and a pointer into a returned one is caught
/// by its generation. ADR-0012 argues why that is enough, and the cost of
/// marking them anyway would be a pair per local in every artifact.
///
/// Mutation: drop the `self.scopes.len() > 1` test in the `Declaration`
/// arm. Every local gets a pair and this fails.
#[test]
fn a_local_the_function_declares_has_no_marker() {
    let lowered = lowered("int f(int n) { int a; int b; a = n; b = a; return b; }\n");

    assert_eq!(markers(function(&lowered, "f")), []);
}

/// A `return` ends the storage of every scope it leaves, innermost first,
/// after the returned value is read and spanned by the `return`.
///
/// C17 6.2.4 p6 ends a block's objects when "execution of that block ends
/// in any way", and a `return` ends every block around it. Two scopes deep,
/// so the order across scopes is pinned as well as the order within one.
///
/// Mutation: delete the `StorageDead` loop in the `Return` arm. Only the
/// three `StorageLive`s are left and this fails. Mutation: walk the scopes
/// outermost first. `a` and `b` close before `c` and this fails. Mutation:
/// mark them `Written`, or span them by the keyword `return` alone. Either
/// way this fails. Moving the loop above the write of the value is what
/// `a_value_returned_out_of_a_nested_scope_is_read_before_its_storage_ends`
/// in `tests/interp.rs` is for, and this fails too.
#[test]
fn a_return_ends_every_scope_it_leaves() {
    let lowered = lowered(
        "int f(int n) { if (n) { int a; int b; { int c; c = 1; return c; } } return 0; }
",
    );
    let f = function(&lowered, "f");

    let marked = markers(f);
    let kinds: Vec<&str> = marked.iter().map(|&(kind, _)| kind).collect();
    assert_eq!(
        kinds,
        [
            "StorageLive",
            "StorageLive",
            "StorageLive",
            "StorageDead",
            "StorageDead",
            "StorageDead"
        ],
        "{marked:?}"
    );
    let (a, b, c) = (marked[0].1, marked[1].1, marked[2].1);
    let closed: Vec<usize> = marked[3..].iter().map(|&(_, local)| local).collect();
    assert_eq!(closed, [c, b, a]);

    // Where they sit: at the end of the block the `return` ends, after the
    // write of the value it returns.
    let block = f
        .blocks()
        .find(|block| {
            block
                .elements
                .iter()
                .any(|element| matches!(element, Element::StorageDead { .. }))
        })
        .expect("a block that ends storage");
    assert!(matches!(block.terminator, Terminator::Return));
    let [
        ..,
        Element::Assign(returned),
        Element::Sequenced { .. },
        Element::StorageDead { .. },
        Element::StorageDead { .. },
        Element::StorageDead { origin, .. },
    ] = &block.elements[..]
    else {
        panic!("the value, then the three ends: {:?}", block.elements);
    };
    assert_eq!(returned.place, Place::local(f.return_place()));
    assert!(matches!(origin, Origin::Generated(_)));
    assert_eq!(lowered.sources.snippet(origin.span()), "return c;");
}

/// A `return` with no value ends the scopes it leaves too.
///
/// The value is the half of the `Return` arm that is optional, and the
/// ends are not part of it.
///
/// Mutation: run the `StorageDead` loop only where the `return` has a
/// value. The `StorageLive` is left unmatched and this fails.
#[test]
fn a_return_with_no_value_ends_the_scope_it_leaves() {
    let lowered = lowered(
        "void f(int n) { if (n) { int x; x = 1; return; } }
",
    );

    let marked = markers(function(&lowered, "f"));
    let [("StorageLive", live), ("StorageDead", dead)] = marked[..] else {
        panic!("one pair, and nothing else: {marked:?}");
    };
    assert_eq!(live, dead);
}

/// A local in a loop body gets its storage back on each iteration.
///
/// C17 6.2.4 p6: an automatic object's lifetime "extends from entry into
/// the block with which it is associated until execution of that block ends
/// in any way". Each iteration enters and ends the body, so each iteration
/// is a fresh lifetime. Without the `StorageLive` the second iteration
/// would be writing into storage the IR says is gone.
///
/// Mutation: emit `StorageDead` and no `StorageLive`. This fails, and the
/// interpreter stops on the second iteration of any loop that declares
/// anything.
#[test]
fn a_local_in_a_loop_body_gets_its_storage_back() {
    let lowered = lowered(
        "int f(void) {\n    int n; int s;\n    n = 0; s = 0;\n    while (n < 3) { int x; x = n; s = s + x; n = n + 1; }\n    return s;\n}\n",
    );
    let f = function(&lowered, "f");

    let marked = markers(f);
    let [(opens, live), (closes, dead)] = marked[..] else {
        panic!("one pair, and nothing else: {marked:?}");
    };
    assert_eq!((opens, closes), ("StorageLive", "StorageDead"));
    assert_eq!(live, dead, "one local, opened and closed");

    // Both are in the body rather than around the loop, which is what makes
    // the second iteration a fresh lifetime rather than a read of storage
    // the first one ended.
    let body: Vec<usize> = f
        .blocks()
        .enumerate()
        .filter(|(_, block)| {
            block.elements.iter().any(|element| {
                matches!(
                    element,
                    Element::StorageLive { .. } | Element::StorageDead { .. }
                )
            })
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(body.len(), 1, "both markers are in one block");
}

/// `main` is given its zero before its body, and nothing else is.
///
/// C17 5.1.2.2.3 p1: reaching the `}` that terminates `main` returns zero,
/// unconditionally. 6.9.1 p12 leaves falling off the end of any other
/// value-returning function undefined, so only `main` gets one.
///
/// Written at the top rather than beside the fall-off, because a `goto` can
/// reach that `}` from anywhere, and a `return` of its own overwrites it.
///
/// **The interpreter cannot show this.** `interp.rs` answers zero for a top
/// frame whose return place nothing wrote, which is the same rule read from
/// the other end, so a program run through it gave the right answer while
/// the IR said nothing. It took a backend, whose output a real machine runs,
/// for that to be a wrong answer: measured, `int main() { fill(7); }` built
/// through `--emit llvm-ir` and `clang -O2` exited 108 where `clang`
/// compiling the same C exited 0.
///
/// Mutation: drop the zero. This fails on the first element, and seven
/// corpus expectations fail with it.
#[test]
fn main_is_given_its_zero_and_nothing_else_is() {
    let lowered = lowered("int main() { } int other() { }");

    let main = function(&lowered, "main");
    let entry = main.blocks().next().expect("a first block");
    let [zero] = assigns(entry)[..] else {
        panic!("one operation");
    };
    assert_eq!(zero.place, Place::local(main.return_place()));
    assert_eq!(zero.value, Rvalue::Use(Operand::Constant(0)));
    assert!(matches!(zero.origin, Origin::Generated(_)));

    let other = function(&lowered, "other");
    let entry = other.blocks().next().expect("a first block");
    assert!(assigns(entry).is_empty());
}

/// The MVP program of `docs/roadmap.md` lowers, which is the first clause
/// of Phase 2's Done-when.
///
/// Mutation: have the `Call` arm write its result into the return place
/// rather than into a temporary. `main` stops reading the call's answer
/// back and this fails.
///
/// Mutation: lower `a + b` as `BinOp::Sub`. The assertion on `add`'s
/// operation fails.
#[test]
fn the_mvp_lowers() {
    let lowered = lowered(
        "int add(int a, int b) {\n    return a + b;\n}\n\nint main() {\n    return add(1, 2);\n}\n",
    );
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let add = function(&lowered, "add");
    assert!(add.is_defined());
    let [entry] = add.blocks().collect::<Vec<_>>()[..] else {
        panic!("one block");
    };
    let [sum, returned] = assigns(entry)[..] else {
        panic!("{:?}", entry.elements);
    };
    let [a, b] = add.parameters().collect::<Vec<_>>()[..] else {
        panic!("two parameters");
    };
    assert_eq!(
        sum.value,
        Rvalue::Binary {
            op: BinOp::Add,
            lhs: Operand::Copy(Place::local(a)),
            rhs: Operand::Copy(Place::local(b)),
        }
    );
    assert_eq!(returned.place, Place::local(add.return_place()));
    assert_eq!(
        returned.value,
        Rvalue::Use(Operand::Copy(sum.place.clone()))
    );
    assert_eq!(entry.terminator, Terminator::Return);

    // A call ends a block, so `return add(1, 2);` is two of them.
    let main = function(&lowered, "main");
    let [entry, after] = main.blocks().collect::<Vec<_>>()[..] else {
        panic!("two blocks");
    };
    // One operation before the call, and it is `main`'s zero: C17
    // 5.1.2.2.3 p1 puts it there whatever the body does.
    let [zero] = assigns(entry)[..] else {
        panic!("one operation before the call");
    };
    assert_eq!(zero.place, Place::local(main.return_place()));
    assert_eq!(zero.value, Rvalue::Use(Operand::Constant(0)));
    assert!(matches!(zero.origin, Origin::Generated(_)));

    let Terminator::Call {
        callee,
        arguments,
        destination,
        then,
        origin,
    } = &entry.terminator
    else {
        panic!("{:?}", entry.terminator);
    };
    assert_eq!(
        lowered.sources.snippet(
            lowered
                .unit
                .function(callee.direct().expect("a direct call"))
                .name
        ),
        "add"
    );
    assert_eq!(arguments, &[Operand::Constant(1), Operand::Constant(2)]);
    assert_eq!(then.map(|then| then.index()), Some(1));
    assert_eq!(lowered.sources.snippet(origin.span()), "add(1, 2)");

    let destination = destination.clone().expect("somewhere to put the answer");
    let [returned] = assigns(after)[..] else {
        panic!("{:?}", after.elements);
    };
    assert_eq!(returned.place, Place::local(main.return_place()));
    assert_eq!(returned.value, Rvalue::Use(Operand::Copy(destination)));
    assert_eq!(after.terminator, Terminator::Return);
}

/// The locals of `f` whose type is `void`.
fn void_locals(lowered: &Lowered, f: &Function) -> Vec<LocalId> {
    f.locals()
        .filter(|&local| matches!(lowered.unit.ty(f.local(local)), Ty::Void))
        .collect()
}

/// A call to a function returning `void` writes nowhere.
///
/// `Terminator::Call::destination` is an `Option` so that `free(p);` need
/// not be given a local to throw its result into, which an analysis would
/// read as an initialisation the source never asked for.
///
/// Mutation: make the temporary for a `void` call again. The destination is
/// `Some` and a `void` local appears, and this fails.
#[test]
fn a_call_to_a_function_returning_void_writes_nowhere() {
    let lowered = lowered(
        "void g(void);
int f(void) { g(); return 0; }
",
    );
    let f = function(&lowered, "f");

    let calls: Vec<_> = f
        .blocks()
        .filter_map(|block| match &block.terminator {
            Terminator::Call { destination, .. } => Some(destination),
            _ => None,
        })
        .collect();
    assert_eq!(calls, [&None]);
    assert_eq!(void_locals(&lowered, f), []);
}

/// A `?:` whose type is `void` has no answer, and neither arm writes one.
///
/// C17 6.5.15 p3 allows both arms to be `void`, and 6.3.2.2 p1 gives a
/// `void` expression no value, so there is nothing for an arm to write.
///
/// Mutation: give a `void` `?:` its answer local back. A `void` local
/// appears and this fails; if the arms write it, an operation appears too.
#[test]
fn a_conditional_of_type_void_writes_no_answer() {
    let lowered = lowered(
        "void g(void);
void h(void);
int f(int c) { c ? g() : h(); return 0; }
",
    );
    let f = function(&lowered, "f");

    assert_eq!(void_locals(&lowered, f), []);
    // The only write is `return 0;`.
    let written: Vec<_> = f
        .blocks()
        .flat_map(assigns)
        .map(|operation| operation.place.clone())
        .collect();
    assert_eq!(written, [Place::local(f.return_place())]);
}

/// A `while` is blocks and edges, and the body comes back to the condition.
///
/// Mutation: end the body with `Goto` the block after the loop rather than
/// the header. The back edge goes and this fails.
///
/// Mutation: evaluate the condition before the header rather than in it.
/// The comparison moves into the block before the loop, the condition is
/// asked once however many turns the loop takes, and this fails.
#[test]
fn a_while_loop_comes_back_to_its_condition() {
    // `n > 0` rather than `n`, because the comparison is an operation and
    // which block holds it is the whole point: a condition evaluated once,
    // before the loop, is a different program that the shape of the edges
    // alone cannot tell apart.
    let lowered = lowered(
        "int f(int n) {\n    while (n > 0) {\n        n = n - 1;\n    }\n    return n;\n}\n",
    );
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let edges = edges(f);
    // The entry goes to the header, the header branches, the body comes
    // back, and the exit returns.
    assert_eq!(edges, vec![vec![1], vec![2, 3], vec![1], vec![]]);

    let blocks: Vec<_> = f.blocks().collect();
    assert!(matches!(blocks[1].terminator, Terminator::Branch { .. }));

    // The same edge again, said as the body's terminator rather than as an
    // index, so that the two ways of asking agree.
    let mut header = Vec::new();
    blocks[0].terminator.successors(&mut header);
    assert_eq!(blocks[2].terminator, Terminator::Goto(header[0]));

    // The condition is asked in the header, which is where the back edge
    // arrives, so the comparison is written there and not before the loop.
    assert!(assigns(blocks[0]).is_empty());
    let [compared] = assigns(blocks[1])[..] else {
        panic!("{:?}", blocks[1].elements);
    };
    assert!(matches!(
        compared.value,
        Rvalue::Binary { op: BinOp::Gt, .. }
    ));
}

/// An `if` with no `else` still has an edge that skips the body.
///
/// Mutation: give the arm with no `else` no block, branching straight to
/// the join. The skipping edge stops being a block of its own and the
/// shape asserted here fails.
#[test]
fn an_if_with_no_else_still_joins() {
    let lowered =
        lowered("int f(int n) {\n    if (n) {\n        n = 0;\n    }\n    return n;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    // The entry branches to the body and to the empty arm, and both reach
    // the join, which returns.
    assert_eq!(edges(f), vec![vec![1, 2], vec![3], vec![3], vec![]]);
}

/// `&&` is a branch, because C says the right operand may not be evaluated.
///
/// C17 6.5.13 p4. Mutation: lower it as an `ir::BinOp`; there is no variant
/// to lower it to, so that mutation does not compile, which is the guard
/// `ir::BinOp`'s doc comment claims.
///
/// Mutation: write the left operand into the answer after the branch rather
/// than before it. The answer of `0 && x` stops being written at all and
/// the assertion on the first block's operations fails.
///
/// Mutation: write the operand itself into the answer rather than whether
/// it is non-zero. `3 && 5` becomes five where C17 6.5.13 p3 says one, and
/// both assertions on the comparison fail.
///
/// Mutation: give the branch the right operand's span, or the whole binary
/// expression's. The last assertion fails and nothing else in the suite
/// does, which is why it is here: this is the one branch the frontend
/// builds whose condition is a temporary, so no diagnostic will ever point
/// at its span and no corpus artifact holds a short circuit.
#[test]
fn a_short_circuit_is_a_branch_and_answers_one_or_zero() {
    let lowered = lowered("int f(int a, int b) {\n    return a && b;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    // The entry branches on the left operand; one arm evaluates the right
    // and both arrive at the join.
    assert_eq!(edges(f), vec![vec![2, 1], vec![], vec![1]]);

    let blocks: Vec<_> = f.blocks().collect();
    let [a, b] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("two parameters");
    };

    // Each arm writes whether its operand is non-zero, because 6.5.13 p3
    // makes the answer 1 or 0 rather than whatever decided it.
    let [decided] = assigns(blocks[0])[..] else {
        panic!("{:?}", blocks[0].elements);
    };
    assert_eq!(
        decided.value,
        Rvalue::Binary {
            op: BinOp::Ne,
            lhs: Operand::Copy(Place::local(a)),
            rhs: Operand::Constant(0),
        }
    );

    let [answered] = assigns(blocks[2])[..] else {
        panic!("{:?}", blocks[2].elements);
    };
    assert_eq!(answered.place, decided.place);
    assert_eq!(
        answered.value,
        Rvalue::Binary {
            op: BinOp::Ne,
            lhs: Operand::Copy(Place::local(b)),
            rhs: Operand::Constant(0),
        }
    );

    // What decides is the left operand, so that is the expression the
    // branch names. Written out as the text rather than compared against a
    // span this test computed, because a test that asks the lowering where
    // it put something agrees with it however wrong both are.
    let Terminator::Branch { origin, .. } = blocks[0].terminator else {
        panic!("{:?}", blocks[0].terminator);
    };
    assert_eq!(lowered.sources.snippet(origin.span()), "a");
}

/// A conditional operator answers what its arm is worth, and not a truth
/// value.
///
/// C17 6.5.15 p4: the value is the operand's, which is what separates it
/// from `&&` and `||` a few lines above in this module.
///
/// Mutation: normalise a `?:` arm the way a short circuit is normalised.
/// `a ? b : c` starts answering 1 or 0 and this fails.
#[test]
fn a_conditional_answers_the_arm_it_took() {
    let lowered = lowered("int f(int a, int b, int c) {\n    return a ? b : c;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [_, b, c] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("three parameters");
    };
    let blocks: Vec<_> = f.blocks().collect();

    // Block 1 is the join, and the arms are the two blocks the branch
    // names, in the order they were reserved.
    assert_eq!(edges(f), vec![vec![2, 3], vec![], vec![1], vec![1]]);
    let [taken] = assigns(blocks[2])[..] else {
        panic!("{:?}", blocks[2].elements);
    };
    let [skipped] = assigns(blocks[3])[..] else {
        panic!("{:?}", blocks[3].elements);
    };
    assert_eq!(taken.value, Rvalue::Use(Operand::Copy(Place::local(b))));
    assert_eq!(skipped.value, Rvalue::Use(Operand::Copy(Place::local(c))));
    assert_eq!(taken.place, skipped.place);
}

/// A function can call itself, which needs its id before its body.
///
/// Mutation: give a function its id only once its body is built. `f` has
/// no id to call and this fails.
#[test]
fn a_recursive_call_names_the_function_it_is_in() {
    let lowered = lowered("int f(int n) {\n    return f(n);\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [entry, _] = f.blocks().collect::<Vec<_>>()[..] else {
        panic!("two blocks");
    };
    let Terminator::Call { callee, .. } = &entry.terminator else {
        panic!("{:?}", entry.terminator);
    };
    assert_eq!(
        lowered.sources.snippet(
            lowered
                .unit
                .function(callee.direct().expect("a direct call"))
                .name
        ),
        "f"
    );
}

/// A function whose body is elsewhere can still be called.
///
/// Mutation: skip `Item::Declaration` when handing out ids. The call has no
/// callee, `SC0304` is reported, and this fails on both counts.
#[test]
fn a_declared_function_can_be_called() {
    let lowered = lowered("int g(int n);\n\nint f(int n) {\n    return g(n);\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let g = function(&lowered, "g");
    assert!(!g.is_defined());
    assert!(function(&lowered, "f").is_defined());
}

/// An expression the frontend could not type is reported, and its function
/// keeps no body.
///
/// `p - q` on two pointers is the case that reaches here: `types.rs` has no
/// `ptrdiff_t` to give it and reports nothing, because the program is valid,
/// so nothing before this stage says the run has a hole in it.
///
/// Mutation: lower an untyped expression as `Ty::INT`. No code is reported
/// and this fails. Mutation: report and lower the rest of the function
/// anyway. `is_defined` starts answering true and this fails.
#[test]
#[ignore = "#638 typed `p - q`, the only input that reached this; see #1298"]
fn an_expression_with_no_type_is_reported_and_lowers_nothing() {
    let lowered = lowered("int f(int *p, int *q) {\n    return p - q;\n}\n");
    assert_eq!(codes(&lowered), ["SC0304"]);
    assert!(!function(&lowered, "f").is_defined());
}

/// A constant reaches the IR as the number `types.rs` read, whatever base
/// it was written in.
///
/// This stage no longer reads a spelling at all, so what is asserted is
/// that it asks and does not re-derive: `010` is eight here because
/// 6.4.4.1 p2 makes it eight there.
///
/// Mutation: have the `Expr::Number` arm push `Operand::Constant(0)`.
/// This fails, and so do `the_mvp_lowers` and three others, which is what
/// says the operand reaches the IR rather than only the test.
#[test]
fn a_constant_reaches_the_ir_as_the_value_the_frontend_read() {
    for (spelling, value) in [("42", 42), ("0", 0), ("0x10", 16), ("010", 8)] {
        let lowered = lowered(&format!("int f(void) {{\n    return {spelling};\n}}\n"));
        assert_eq!(codes(&lowered), Vec::<String>::new(), "{spelling}");

        let f = function(&lowered, "f");
        let [block] = f.blocks().collect::<Vec<_>>()[..] else {
            panic!("one block");
        };
        let [returned] = assigns(block)[..] else {
            panic!("{:?}", block.elements);
        };
        assert_eq!(
            returned.value,
            Rvalue::Use(Operand::Constant(value)),
            "{spelling}"
        );
    }
}

/// A constant the frontend could not read is said once and lowered not at
/// all.
///
/// Two halves, and the first is the one that is easy to lose. `types.rs`
/// has already pointed a caret at the spelling, so a report here would be
/// a second one at the same place, and for `123abc` its note would say the
/// fault is this compiler's when it is the program's.
///
/// The second half, that `f` is left a declaration, is held by `typed`
/// rather than by the `Expr::Number` arm: the arm is never reached for
/// these programs, which its own comment says and which was measured. So
/// the mutation below is the only one that reaches either half from here.
///
/// Mutation: let `typed` report for an `Expr::Number` too. Two codes and
/// this fails, and so do the corpus cases
/// `a_constant_no_integer_type_here_can_hold`,
/// and `a_spelling_that_is_not_a_constant`, whose blessed stderr picks up
/// the second diagnostic. Two guards rather than one, which is worth
/// knowing because this test is the only one of the three that also says
/// the function is left a declaration.
#[test]
fn a_constant_the_frontend_could_not_read_is_reported_once_and_lowers_nothing() {
    for (spelling, code) in [
        ("1.5", "SC0305"),
        ("18446744073709551615", "SC0305"),
        ("9999999999999999999999999999999999999999", "SC0305"),
        ("123abc", "SC0106"),
        ("09", "SC0106"),
    ] {
        let lowered =
            lowered_after_a_report(&format!("int f(void) {{\n    return {spelling};\n}}\n"));
        assert_eq!(codes(&lowered), [code], "{spelling}");
        assert!(!function(&lowered, "f").is_defined(), "{spelling}");
    }
}

/// A type the IR cannot hold is reported at the declaration that wrote it.
///
/// The IR holds a variable length array of elements it can size (#1209),
/// and an array of variable length arrays is not one: its element has no
/// size until it runs. Lowering one as a pointer would tell the memory
/// analysis that one object is another. Chosen for what the IR cannot hold,
/// and stops testing this the day it can.
///
/// Mutation: lower an array of any length as a pointer to its element.
/// Nothing is reported and this fails.
#[test]
fn a_type_the_ir_cannot_hold_is_reported() {
    let lowered = lowered("int f(int n) {\n    int a[n][n];\n    return 0;\n}\n");
    assert_eq!(codes(&lowered), ["SC0304"]);
    assert!(!function(&lowered, "f").is_defined());
}

/// A name that is neither a local nor an object with static storage
/// duration is reported where it is used: a file-scope object whose type the
/// IR cannot hold, a struct with a `const` member, is passed over where it is
/// declared and has nothing to be.
///
/// Mutation: give a use with no local the return place instead. Nothing is
/// reported, `f` gains a body that writes to the wrong place, and this
/// fails.
#[test]
fn a_name_the_ir_cannot_reach_is_reported() {
    let lowered =
        lowered("struct C { const int a; int b; } g;\n\nint f(void) {\n    return g.b;\n}\n");
    assert_eq!(codes(&lowered), ["SC0304"]);
    assert!(!function(&lowered, "f").is_defined());
}

/// One function's refusal is not another's.
///
/// Mutation: stop lowering at the first function that fails. `good` loses
/// its body and this fails.
#[test]
fn a_function_that_cannot_be_lowered_does_not_take_the_others_with_it() {
    let lowered = lowered(
        "int bad(int n) {\n    int a[n][n];\n    return 0;\n}\n\nint good(void) {\n    return 1;\n}\n",
    );
    assert_eq!(codes(&lowered), ["SC0304"]);
    assert!(!function(&lowered, "bad").is_defined());
    assert!(function(&lowered, "good").is_defined());
}

/// What a statement after a `return` becomes.
///
/// C allows it and the parser reads it, so the lowering has to put it
/// somewhere: it opens a block nothing jumps to, which is what unreachable
/// code is.
///
/// Mutation: keep the block open after a terminator. The statement after
/// the `return` is written into a block that was already filled, which is
/// `fill_block`'s panic.
#[test]
fn a_statement_after_a_return_is_a_block_nothing_reaches() {
    let lowered = lowered("int f(int n) {\n    return n;\n    n = 1;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let edges = edges(f);
    assert_eq!(edges.len(), 2);
    assert!(edges.iter().all(|successors| successors.is_empty()));
    assert!(
        !edges
            .iter()
            .skip(1)
            .any(|successors| successors.contains(&1))
    );
}

/// Every operation says where in the source it came from.
///
/// The program touches every place an operation is made: an assignment, a
/// binary operator, a unary one, an address, an increment, a short circuit,
/// a conditional, a call and a return. A shorter one would leave most of
/// those unwatched, which is what this test did before somebody mutated the
/// arm it was not watching and nothing failed.
///
/// Mutation: give any one of them `Origin::Generated` instead. The
/// assertion that the source wrote it fails, and with it the promise that a
/// diagnostic about this operation can quote what the user typed.
#[test]
fn every_operation_says_the_source_wrote_it() {
    let lowered = lowered(
        "int g(int *q);\n\nint f(int n) {\n    int *p;\n    p = &n;\n    n = -n;\n    n++;\n    n = n && 1;\n    n = n ? 2 : 3;\n    n = n + g(p);\n    return n;\n}\n",
    );
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let mut seen = 0;
    for block in f.blocks() {
        for operation in assigns(block) {
            assert!(
                matches!(operation.origin, Origin::Written(_)),
                "{:?}",
                operation.origin
            );
            assert!(!lowered.sources.snippet(operation.origin.span()).is_empty());
            seen += 1;
        }

        // A call is a terminator and carries the same field, so it answers
        // the same question the operations do.
        if let Terminator::Call { origin, .. } = &block.terminator {
            assert!(matches!(origin, Origin::Written(_)), "{origin:?}");
            seen += 1;
        }
    }

    assert!(seen > 15, "the program makes more than fifteen of them");
}

/// The one operation a function's only block ends up holding before it
/// returns, for a program of the shape the operator tests below use.
fn only_operation(lowered: &Lowered, name: &str) -> Operation {
    let function = function(lowered, name);
    let blocks: Vec<_> = function.blocks().collect();
    let [computed, _returned] = assigns(blocks[0])[..] else {
        panic!("{:?}", blocks[0].elements);
    };
    computed.clone()
}

/// Every binary operator becomes the one it means.
///
/// The expected side is written out rather than taken from `binary`,
/// because a table built the way the code builds one compares the code
/// with itself. `&&` and `||` are absent because they are
/// branches, which the test above holds.
///
/// Mutation: map any one of these to another variant, `Mul` to `Div` say.
/// This fails, naming the operator that moved.
#[test]
fn every_binary_operator_lowers_to_the_one_it_means() {
    for (spelling, expected) in [
        ("*", BinOp::Mul),
        ("/", BinOp::Div),
        ("%", BinOp::Rem),
        ("+", BinOp::Add),
        ("-", BinOp::Sub),
        ("<<", BinOp::Shl),
        (">>", BinOp::Shr),
        ("<", BinOp::Lt),
        (">", BinOp::Gt),
        ("<=", BinOp::Le),
        (">=", BinOp::Ge),
        ("==", BinOp::Eq),
        ("!=", BinOp::Ne),
        ("&", BinOp::BitAnd),
        ("^", BinOp::BitXor),
        ("|", BinOp::BitOr),
    ] {
        let lowered = lowered(&format!(
            "int f(int a, int b) {{\n    return a {spelling} b;\n}}\n"
        ));
        assert_eq!(codes(&lowered), Vec::<String>::new(), "{spelling}");

        let f = function(&lowered, "f");
        let [a, b] = f.parameters().collect::<Vec<_>>()[..] else {
            panic!("two parameters");
        };
        assert_eq!(
            only_operation(&lowered, "f").value,
            Rvalue::Binary {
                op: expected,
                lhs: Operand::Copy(Place::local(a)),
                rhs: Operand::Copy(Place::local(b)),
            },
            "{spelling}"
        );
    }
}

/// Every unary operator becomes the one it means, and `+` becomes nothing.
///
/// C17 6.5.3.3 p2 makes unary `+` the value of its operand, so there is no
/// operation for it to become.
///
/// Mutation: map `-` to `UnOp::Not`, or give `+` an operation of its own.
/// This fails on the operator that moved.
#[test]
fn every_unary_operator_lowers_to_the_one_it_means() {
    for (spelling, expected) in [
        ("-", Some(UnOp::Neg)),
        ("!", Some(UnOp::Not)),
        ("~", Some(UnOp::BitNot)),
        ("+", None),
    ] {
        let lowered = lowered(&format!("int f(int a) {{\n    return {spelling}a;\n}}\n"));
        assert_eq!(codes(&lowered), Vec::<String>::new(), "{spelling}");

        let f = function(&lowered, "f");
        let [a] = f.parameters().collect::<Vec<_>>()[..] else {
            panic!("one parameter");
        };
        let blocks: Vec<_> = f.blocks().collect();

        match expected {
            Some(op) => {
                let [applied, _] = assigns(blocks[0])[..] else {
                    panic!("{:?}", blocks[0].elements);
                };
                assert_eq!(
                    applied.value,
                    Rvalue::Unary {
                        op,
                        operand: Operand::Copy(Place::local(a)),
                    },
                    "{spelling}"
                );
            }
            None => {
                let [returned] = assigns(blocks[0])[..] else {
                    panic!("{:?}", blocks[0].elements);
                };
                assert_eq!(
                    returned.value,
                    Rvalue::Use(Operand::Copy(Place::local(a))),
                    "{spelling}"
                );
            }
        }
    }
}

/// What a pointer reaches is a place, and it is not the pointer's place.
///
/// The memory axis of `docs/safety-model.md` turns on this: `p` and `*p`
/// are two places, and an analysis told they are one would say a pointer is
/// live when what it points at is not.
///
/// Mutation: drop the `Deref` that `finish_place` pushes. Reading and
/// writing both land on the pointer itself and this fails.
#[test]
fn a_pointer_is_read_and_written_through_a_deref() {
    let lowered = lowered("int f(int *p) {\n    *p = 1;\n    return *p;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [p] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("one parameter");
    };
    let pointee = Place::new(p, vec![Projection::Deref]);
    let blocks: Vec<_> = f.blocks().collect();
    // **And no read of `*p` after the store**: the statement discards the
    // assignment's value, so nothing reads it back (#1137).
    let [written, returned] = assigns(blocks[0])[..] else {
        panic!("{:?}", blocks[0].elements);
    };

    assert_eq!(written.place, pointee);
    assert_eq!(written.value, Rvalue::Use(Operand::Constant(1)));
    assert_eq!(returned.place, Place::local(f.return_place()));
    // Reading through the pointer reads what it points at, which is the
    // assertion a lowering that dropped the projection would fail.
    assert_eq!(returned.value, Rvalue::Use(Operand::Copy(pointee)));
    assert_ne!(written.place, Place::local(p));
}

/// A pointer's type is a pointer, however many times over.
///
/// Mutation: have `ty` stop wrapping, so every pointer becomes what it
/// points at. The three parameters below become one type and this fails.
#[test]
fn a_pointer_type_is_not_the_type_it_points_at() {
    let lowered = lowered("int f(int **pp, int *p, char c) {\n    return 0;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [pp, p, c] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("three parameters");
    };
    let int = f.local(f.return_place());

    assert_eq!(lowered.unit.ty(f.local(p)), Ty::Pointer(int));
    assert_eq!(lowered.unit.ty(f.local(pp)), Ty::Pointer(f.local(p)));
    assert_eq!(lowered.unit.ty(f.local(c)), Ty::CHAR);
    assert_ne!(f.local(c), int);
}

/// Taking an address is the one operation that turns a place into a value.
///
/// Mutation: lower `&x` as a copy of `x`. The lifetime analysis loses the
/// only shape it starts from, and this fails.
#[test]
fn an_address_is_taken_of_the_place_it_names() {
    let lowered = lowered("int f(int n) {\n    int *p;\n    p = &n;\n    return 0;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [n] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("one parameter");
    };
    let taken = f
        .blocks()
        .flat_map(|block| assigns(block).into_iter().cloned().collect::<Vec<_>>())
        .find(|operation| matches!(operation.value, Rvalue::Address(_)))
        .expect("an address is taken");

    assert_eq!(taken.value, Rvalue::Address(Place::local(n)));
}

/// A subscript and the arithmetic it is defined as are one shape.
///
/// C17 6.5.2.1 p2 makes `E1[E2]` mean `(*((E1)+(E2)))`, so both spellings
/// work the address out into a local and reach through it. An analysis
/// asking what an access touches then has one thing to read rather than
/// two spellings of it.
///
/// Mutation: have `begin_value` ask for the operand's place under a `*`.
/// `*(p + i)` stops lowering, `SC0304` is reported, and this fails.
///
/// Mutation: swap the base and the index in `finish_place`. The address is
/// worked out from the wrong operand and this fails.
///
/// Mutation: give the subscript a `Projection::Index` on the base's place
/// instead. The two spellings stop agreeing and this fails.
#[test]
fn an_element_is_reached_by_a_subscript_and_by_arithmetic() {
    let lowered =
        lowered("int f(int *p, int i) {\n    p[i] = 1;\n    *(p + i) = 2;\n    return p[i];\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [p, i] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("two parameters");
    };
    let address = Rvalue::Binary {
        op: BinOp::Add,
        lhs: Operand::Copy(Place::local(p)),
        rhs: Operand::Copy(Place::local(i)),
    };
    let operations: Vec<_> = f
        .blocks()
        .flat_map(|block| assigns(block).into_iter().cloned().collect::<Vec<_>>())
        .collect();

    // Both spellings work the address out first and reach through it, and
    // neither leaves a projection rooted at the pointer itself.
    let addressed: Vec<_> = operations
        .iter()
        .filter(|operation| operation.value == address)
        .map(|operation| operation.place.local)
        .collect();
    let reached: Vec<_> = operations
        .iter()
        .filter(|operation| operation.place.steps() == [Projection::Deref])
        .map(|operation| operation.place.local)
        .collect();

    assert_eq!(addressed.len(), 3, "one per subscript and one per `p + i`");
    assert_eq!(reached, addressed[..2], "the two writes reach through it");
    assert!(
        operations
            .iter()
            .all(|operation| operation.place.local != p || operation.place.steps().is_empty()),
        "nothing is a projection of the pointer itself"
    );

    // The last one is the read, and it reaches through an address of its
    // own rather than through either write's.
    let [returned] = &operations[operations.len() - 1..] else {
        panic!("a return");
    };
    assert_eq!(returned.place, Place::local(f.return_place()));
    assert_eq!(
        returned.value,
        Rvalue::Use(Operand::Copy(Place::new(
            addressed[2],
            vec![Projection::Deref]
        )))
    );
}

/// A comma evaluates its left operand and answers its right.
///
/// C17 6.5.17 p2. Mutation: answer the left operand. This fails.
#[test]
fn a_comma_answers_its_right_operand() {
    let lowered = lowered("int f(int a, int b) {\n    return (a, b);\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [_, b] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("two parameters");
    };
    // The left operand is evaluated and dropped, and a name needs no
    // operation to be evaluated, so the only operation is the return.
    let [returned] = assigns(f.blocks().next().expect("a block"))[..] else {
        panic!("one operation");
    };
    assert_eq!(returned.place, Place::local(f.return_place()));
    assert_eq!(returned.value, Rvalue::Use(Operand::Copy(Place::local(b))));
}

/// A compound assignment is the assignment C says it stands for.
///
/// C17 6.5.16.2 p3 makes `a -= b` mean `a = a - b` except that `a` is
/// evaluated once, so it lowers to two operations: the subtraction into a
/// temporary of the promoted type, and the place written from that. Writing
/// the subtraction straight into `a` is shorter and says the arithmetic
/// happened at `a`'s width, which is false whenever `a` is narrower than
/// `int`, and is what made `char c; c += 100;` a program this compiler
/// stopped on.
///
/// Mutation: swap the operands, so `a -= b` means `b - a`. This fails.
/// Mutation: write the `Binary` into `a` and drop the temporary. The
/// assertions below fail, and so does
/// `a_compound_assignment_on_a_char_is_not_undefined` in
/// `crates/safec-c/tests/interp.rs`.
#[test]
fn a_compound_assignment_is_the_assignment_it_stands_for() {
    let lowered = lowered("int f(int a, int b) {\n    a -= b;\n    return a;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let [a, b] = f.parameters().collect::<Vec<_>>()[..] else {
        panic!("two parameters");
    };
    let operations: Vec<_> = f
        .blocks()
        .flat_map(|block| assigns(block).into_iter().cloned().collect::<Vec<_>>())
        .collect();

    let computed = operations[0].place.local;
    assert!(operations[0].place.steps().is_empty());
    assert_ne!(
        computed, a,
        "the subtraction does not happen at `a`'s width"
    );
    assert_eq!(
        f.local(computed),
        f.local(a),
        "`int`, being the promoted type"
    );
    assert_eq!(
        operations[0].value,
        Rvalue::Binary {
            op: BinOp::Sub,
            lhs: Operand::Copy(Place::local(a)),
            rhs: Operand::Copy(Place::local(b)),
        }
    );

    assert_eq!(operations[1].place, Place::local(a));
    assert_eq!(
        operations[1].value,
        Rvalue::Use(Operand::Copy(Place::local(computed)))
    );
}

/// An increment answers differently before and after.
///
/// C17 6.5.2.4 p2 makes the postfix form answer the value before the
/// increment, and 6.5.3.1 p2 makes the prefix form answer the one after.
/// Both write the same thing to the same place.
///
/// Mutation: keep the old value for the prefix form rather than the
/// postfix one. The two functions below lower alike and this fails.
#[test]
fn an_increment_answers_before_or_after_the_write() {
    let after = lowered("int f(int n) {\n    return n++;\n}\n");
    let before = lowered("int f(int n) {\n    return ++n;\n}\n");
    assert_eq!(codes(&after), Vec::<String>::new());
    assert_eq!(codes(&before), Vec::<String>::new());

    let taken = |lowered: &Lowered| {
        let f = function(lowered, "f");
        let operations: Vec<_> = f
            .blocks()
            .flat_map(|block| assigns(block).into_iter().cloned().collect::<Vec<_>>())
            .collect();
        // Whether the copy of the old value is taken before the write or
        // the copy of the new one after it is the whole difference.
        let stepped = operations
            .iter()
            .position(|operation| matches!(operation.value, Rvalue::Binary { .. }))
            .expect("an increment");
        let held = operations
            .iter()
            .position(|operation| {
                matches!(&operation.value, Rvalue::Use(Operand::Copy(place))
                        if place.local == f.parameters().next().expect("a parameter"))
            })
            .expect("a copy of the place");
        held < stepped
    };

    assert!(taken(&after), "the postfix form keeps the value it had");
    assert!(
        !taken(&before),
        "the prefix form answers the value it wrote"
    );
}

/// A `for` becomes a header, a body, a step and an exit.
///
/// C17 6.8.5.3 p1 puts the step at the end of the body and the condition
/// before each turn, and p2 makes an absent condition a non-zero constant,
/// so a `for (;;)` has no exit edge of its own.
///
/// Mutation: send a `for` with no condition to the block after the loop.
/// The loop stops being one and this fails.
///
/// Mutation: put the step before the body rather than after it. The
/// assertion on which block holds it fails.
#[test]
fn a_for_loop_asks_before_each_turn_and_steps_after_each_body() {
    let counted = lowered(
        "int f(int n) {\n    int i;\n    for (i = 0; i < n; i = i + 1) {\n        n = n - 1;\n    }\n    return n;\n}\n",
    );
    assert_eq!(codes(&counted), Vec::<String>::new());

    let f = function(&counted, "f");
    // The entry runs the initialiser and goes to the header; the header
    // asks and branches; the body runs, steps, and comes back.
    assert_eq!(edges(f), vec![vec![1], vec![2, 3], vec![1], vec![]]);

    // The body holds its own statement and the step after it, the step
    // last. Each is a full expression whose value is discarded, so neither
    // reads its value back (#1137).
    let blocks: Vec<_> = f.blocks().collect();
    let body = assigns(blocks[2]);
    let [_, _, sum, stepped] = body[..] else {
        panic!("{body:?}");
    };
    assert_eq!(stepped.value, Rvalue::Use(Operand::Copy(sum.place.clone())));
    assert_eq!(
        sum.value,
        Rvalue::Binary {
            op: BinOp::Add,
            lhs: Operand::Copy(stepped.place.clone()),
            rhs: Operand::Constant(1),
        }
    );

    let forever = lowered("int f(int n) {\n    for (;;) {\n        n = n - 1;\n    }\n}\n");
    assert_eq!(codes(&forever), Vec::<String>::new());

    let f = function(&forever, "f");
    let edges = edges(f);
    let [entry, header, body, after] = &edges[..] else {
        panic!("{edges:?}");
    };
    assert_eq!(entry, &vec![1]);
    assert_eq!(header, &vec![2]);
    assert_eq!(body, &vec![1]);
    assert_eq!(after, &Vec::<usize>::new());
}

/// A prototype and the definition under it are one function.
///
/// Keyed by the span of the name they would be two, because the resolver
/// answers with whichever declaration was in scope, so a call written
/// between them would reach a function with no body.
///
/// Mutation: key the function map on the name's span. Two `add`s appear,
/// the call reaches the one with no body, and this fails.
#[test]
fn a_prototype_and_its_definition_are_one_function() {
    let lowered = lowered(
        "int add(int a, int b);\n\nint main(void) {\n    return add(1, 2);\n}\n\nint add(int a, int b) {\n    return a + b;\n}\n",
    );
    assert_eq!(codes(&lowered), Vec::<String>::new());
    assert_eq!(lowered.unit.functions().len(), 2);

    let add = function(&lowered, "add");
    assert!(add.is_defined());

    let main = function(&lowered, "main");
    let entry = main.blocks().next().expect("a block");
    let Terminator::Call { callee, .. } = &entry.terminator else {
        panic!("{:?}", entry.terminator);
    };
    assert!(
        lowered
            .unit
            .function(callee.direct().expect("a direct call"))
            .is_defined()
    );
}

/// The value of an assignment is what was assigned, and a call cannot
/// change it afterwards.
///
/// C17 6.5.16 p3 fixes the value at the assignment, and 6.5.2.2 p10 makes a
/// callee's execution indeterminately sequenced with the rest of the
/// expression, so `(b = 1) + g(&b)` is one plus whatever `g` answers
/// however `g` treats `b`.
///
/// Mutation: push the assigned place itself as the value rather than a copy
/// of it. The addition reads `b` after the call and this fails.
#[test]
fn the_value_of_an_assignment_is_taken_before_a_call_can_change_it() {
    let lowered =
        lowered("int g(int *p);\n\nint f(void) {\n    int b;\n    return (b = 1) + g(&b);\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let blocks: Vec<_> = f.blocks().collect();
    let Terminator::Call { .. } = &blocks[0].terminator else {
        panic!("{:?}", blocks[0].terminator);
    };

    // Whatever the addition reads for the left operand was written before
    // the call, which is what the block boundary says.
    let added = assigns(blocks[1])
        .into_iter()
        .find_map(|operation| match &operation.value {
            Rvalue::Binary {
                op: BinOp::Add,
                lhs,
                ..
            } => Some(lhs.clone()),
            _ => None,
        })
        .expect("an addition");
    let Operand::Copy(read) = added else {
        panic!("{added:?}");
    };
    assert!(
        assigns(blocks[0])
            .into_iter()
            .any(|operation| operation.place == read),
        "the left operand is a place written before the call"
    );
}

/// An expression that names no place is reported where it is written.
///
/// `types.rs` refuses `1 = 2` first, under C17 6.5.16 p2, as `SC0318`, and
/// the driver does not lower a tree it reported about. This is the
/// lowering's own defence for when that gate is open, so it is asked after
/// the report.
///
/// Mutation: refuse it without reporting. Only the type check's code comes
/// back and this fails.
#[test]
fn an_expression_that_names_no_place_is_reported() {
    let lowered = lowered_after_a_report("int f(void) {\n    1 = 2;\n    return 0;\n}\n");
    assert_eq!(codes(&lowered), ["SC0318", "SC0304"]);
    assert!(!function(&lowered, "f").is_defined());
}

/// A call whose callee has no type is reported.
///
/// The report comes from the type check having no type for the call rather
/// than from `callee`, which is what `callee`'s own doc comment says: a
/// callee that could name a pointer is refused at its declaration, because
/// the IR has no function type to give it.
///
/// The callee is `p - q`, which the type check leaves untyped without a
/// report, because C17 6.5.6 p9 makes it a `ptrdiff_t` and this compiler
/// has no name for one. Two inputs before it, a callee that is not a
/// function and a conditional over two different functions, are each
/// reported by the type check now, as `SC0306`.
///
/// Mutation: refuse an untyped expression without reporting. This fails.
#[test]
#[ignore = "#638 typed `p - q`, the only input that reached this; see #1298"]
fn a_call_whose_callee_has_no_type_is_reported() {
    let lowered = lowered("int f(int *p, int *q) {\n    return (p - q)(1);\n}\n");
    assert_eq!(codes(&lowered), ["SC0304"]);
    assert!(!function(&lowered, "f").is_defined());
}

/// A parameter whose array the adjustment would lose is refused here even
/// where the type check let it through.
///
/// The driver does not lower a tree the type check reported about, so the
/// element and the constant length `types.rs` refuses under C17 6.7.6.2 p1
/// never reach this stage in a run. This is the lowering's own defence for
/// them, asked with that gate open.
///
/// Mutation: in `adjusted_without_loss`, stop asking the element, or stop
/// asking whether a constant length is positive. That function lowers, the
/// `SC0304` goes and this fails.
#[test]
fn a_parameter_whose_array_the_adjustment_would_lose_is_refused() {
    for text in [
        "int f(void a[]) {
    return 0;
}
",
        "int f(int a[0]) {
    return 0;
}
",
    ] {
        let lowered = lowered_after_a_report(text);
        assert!(codes(&lowered).contains(&"SC0304".to_owned()), "{text}");
    }
}

/// A constant expression lowers to the constant it is, and nothing that is not
/// one does.
///
/// C17 6.6 p2 lets a constant expression be evaluated during translation,
/// and `types.rs` gives one a value only where every operand is a constant,
/// so `p = 1 - 1` is the null pointer `p = 0` is, and `if (1 == 1)` is the
/// `Goto` that `decided` makes of `if (1)`. `(x, 1)` is not a constant
/// expression by 6.6 p3 and stays a `Branch`.
///
/// Mutation: lower a constant expression's operands rather than its value,
/// or a constant `?:`'s. A `Binary` or a branch appears, and this fails. Mutation:
/// give a comma a value. The `while` is a `Goto`, and this fails.
#[test]
fn a_constant_expression_lowers_to_its_constant() {
    let lowered = lowered(concat!(
        "int f(int *p, int x) {\n",
        "    p = 1 - 1;\n",
        "    x = 1 ? 2 : 3;\n",
        "    if (1 == 1) {\n",
        "        x = 2;\n",
        "    }\n",
        "    while ((x, 1)) {\n",
        "        x = 3;\n",
        "    }\n",
        "    return 0;\n",
        "}\n",
    ));
    let f = function(&lowered, "f");
    let mut parameters = f.parameters();
    let (p, x) = (
        parameters.next().expect("`p`"),
        parameters.next().expect("`x`"),
    );

    let operations: Vec<&Operation> = f.blocks().flat_map(assigns).collect();
    assert!(
        operations
            .iter()
            .any(|operation| operation.place == Place::local(p)
                && operation.value == Rvalue::Use(Operand::Constant(0))),
        "{operations:?}"
    );
    assert!(
        operations
            .iter()
            .any(|operation| operation.place == Place::local(x)
                && operation.value == Rvalue::Use(Operand::Constant(2))),
        "{operations:?}"
    );
    assert!(
        !operations
            .iter()
            .any(|operation| matches!(operation.value, Rvalue::Binary { .. })),
        "{operations:?}"
    );
    let branches = f
        .blocks()
        .filter(|block| matches!(block.terminator, Terminator::Branch { .. }))
        .count();
    assert_eq!(branches, 1, "only the `while` asks at run time");
}

/// A parameter whose array length is a positive constant loses nothing to
/// the adjustment, and lowers, whether the length is a literal or not.
///
/// Mutation: in `adjusted_without_loss`, ask only of a literal length, or
/// ask for a length greater than one. `f` or `g` is refused and this fails.
#[test]
fn a_parameter_whose_array_length_is_a_positive_constant_lowers() {
    for (name, text) in [
        ("f", "int f(int a[1 + 1]) {\n    return 0;\n}\n"),
        ("g", "int g(int a[1]) {\n    return 0;\n}\n"),
    ] {
        let lowered = lowered(text);
        assert!(function(&lowered, name).is_defined(), "{text}");
    }
}

/// A call to a function whose signature was refused says nothing more.
///
/// The declaration is where the problem is and where it is reported; a
/// second diagnostic on an ordinary call would be blaming code that is
/// fine.
///
/// Mutation: report at the call as well. Two codes come back and this
/// fails.
#[test]
fn a_call_to_a_refused_function_is_not_reported_twice() {
    let lowered = lowered(
        "int g(int n, int (*a)[n]);\n\nint f(void) {\n    return g(1, 0) + (*g)(1, 0) + (&g)(1, 0);\n}\n",
    );
    assert_eq!(codes(&lowered), ["SC0304"]);
}

/// A block-scope static named like a function whose declaration was refused
/// is the static, and a call through it is lowered.
///
/// Mutation: drop the `static_named` test from
/// `Lowering::names_a_refused_function`; the call is taken for one to the
/// refused function, `f` has no body, and this fails.
#[test]
fn a_static_named_like_a_refused_function_is_called() {
    let lowered = lowered(
        "int g(int n, int (*a)[n]);\n\nint f(void) {\n    static int (*g)(void);\n    if (g)\n        return g();\n    return 0;\n}\n",
    );
    assert_eq!(codes(&lowered), ["SC0304"]);
    assert!(function(&lowered, "f").is_defined());
}

/// A call in a parameter's length keeps its edge to what follows, even one
/// to a function C says does not return, because a length is not a full
/// expression and another parameter's length may be evaluated first (C17
/// 6.7.6 p3). Only one of the four names `DOES_NOT_RETURN` lists, declared
/// returning something other than `void`, reaches it, since a `void` length
/// is refused; `exit` returning `int` is used here. 7.1.3 makes that
/// program undefined, and this compiler accepts it, so it still has to
/// read `*p`.
///
/// Mutation: have `Lowering::walk` set `root` whether or not its root is a
/// full expression; the call to `exit` ends the entry block with nowhere
/// to go, the read of `*p` lands where nothing reaches, and this fails.
#[test]
fn a_call_in_a_parameter_s_length_keeps_its_continuation() {
    let lowered =
        lowered("int exit(int);\nint f(int *p, int a[exit(1)], int b[*p]) {\n    return 0;\n}\n");
    let blocks: Vec<&Block> = function(&lowered, "f").blocks().collect();

    let Terminator::Call { then, .. } = &blocks[0].terminator else {
        panic!("{:?}", blocks[0].terminator);
    };
    assert_eq!(then.map(|then| then.index()), Some(1));
}

/// A prototype's non-constant length is accepted and never evaluated: C17
/// 6.7.6.2 p5 treats it as `*` at function prototype scope, and only a
/// definition has an entry for 6.9.1 p10 to evaluate it on.
///
/// Mutation: have `adjusted_without_loss` refuse an outermost length that
/// is not a constant again; `g` is `SC0304` and this fails. Mutation: have
/// `Lowering::first_untyped` answer a node that has a type; `h`, a comma
/// whose every part is typed, is `SC0304`. What it misses, rather than
/// what it wrongly finds, is held by the corpus case
/// `an_untyped_part_of_a_prototype_s_length_is_refused`.
#[test]
fn a_prototype_s_parameter_length_is_accepted_and_not_evaluated() {
    let lowered = lowered("int g(int n, int a[n = 2]);\nint h(int n, int m, int a[(n, m)]);\n");

    assert_eq!(codes(&lowered), Vec::<String>::new());
    let g = function(&lowered, "g");
    assert!(!g.is_defined());
    assert_eq!(g.parameters().count(), 2);
    assert_eq!(function(&lowered, "h").parameters().count(), 3);
}

/// A parameter whose array declarator adjusting it would lose is refused as
/// this compiler's gap, and the note claims nothing about the program:
/// `int a[n][n]` is C, whose adjusted pointer has a type this IR cannot
/// hold, and `int a[*(p - q)]` is not (C17 6.5.3.2 p2, refused by `clang`
/// even without `-pedantic-errors`), a length the type check could not
/// ask about, because `p - q` has no type, and which a prototype never
/// evaluates.
///
/// Mutation: have the note in `Lowering::signature` say "rather than a
/// fault in the program" again. Mutation: have `adjusted_without_loss`
/// accept an outermost length nobody typed; the second input lowers with
/// nothing said. Each fails this.
#[test]
#[ignore = "#638 typed `p - q`, the only input that reached this; see #1298"]
fn a_parameter_adjusting_would_lose_is_refused_without_saying_the_program_is_valid() {
    for text in [
        "int f(int n, int a[n][n]);\n",
        "int f(int *p, int *q, int a[*(p - q)]);\n",
    ] {
        let lowered = lowered(text);
        assert_eq!(codes(&lowered), ["SC0304"], "{text}");
        let notes: Vec<&str> = lowered
            .diagnostics
            .diagnostics()
            .iter()
            .flat_map(Diagnostic::notes)
            .map(String::as_str)
            .collect();
        assert_eq!(
            notes,
            ["this is a gap in this compiler: whether this parameter is valid C is not checked"],
            "{text}"
        );
    }
}

/// An expression the frontend left untyped, and said nothing about, is
/// refused as this compiler's gap, and the note claims nothing about the
/// program: `int x = p - q;` is C, and `(p - q) < p` is not (C17 6.5.8 p2,
/// refused by `clang` under `-pedantic-errors`), and the type check could
/// ask neither, because `p - q` has no type.
///
/// Mutation: have `Lowering::typed` exempt every untyped expression rather
/// than only a constant; neither is refused. Mutation: have the note say
/// "rather than a fault in the program" again. Each fails this.
#[test]
#[ignore = "#638 typed `p - q`, the only input that reached this; see #1298"]
fn an_expression_nothing_typed_is_refused_without_saying_the_program_is_valid() {
    for text in [
        "int f(int *p, int *q) {\n    int x = p - q;\n    return x;\n}\n",
        "int f(int *p, int *q) {\n    return (p - q) < p;\n}\n",
    ] {
        let lowered = lowered(text);
        assert_eq!(codes(&lowered), ["SC0304"], "{text}");
        let notes: Vec<&str> = lowered
            .diagnostics
            .diagnostics()
            .iter()
            .flat_map(Diagnostic::notes)
            .map(String::as_str)
            .collect();
        assert_eq!(
            notes,
            ["this is a gap in this compiler: whether this expression is valid C is not checked"],
            "{text}"
        );
    }
}

/// An expression deeper than the parser's own nesting limit still lowers.
///
/// A chain folded by a loop adds a level to the tree per operator and none
/// to the parser's count, which is what killed the tree printer once. Ten
/// thousand terms is far past `parser::MAX_NESTING` and nowhere near the
/// native stack.
///
/// Mutation: walk an expression by recursion. The process dies rather than
/// failing, which is why this test exists at all: a stack overflow is not a
/// panic anything can catch.
#[test]
fn an_expression_deeper_than_the_parser_nests_still_lowers() {
    let terms = 10_000;
    let mut program = String::from("int f(int a) {\n    return a");
    for _ in 0..terms {
        program.push_str(" + a");
    }
    program.push_str(";\n}\n");

    let lowered = lowered(&program);
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let operations: usize = f.blocks().map(|block| assigns(block).len()).sum();
    // One per operator, and one more writing the answer into the return
    // place.
    assert_eq!(operations, terms + 1);
}

/// A chain of operators none of which writes is lowered without walking any
/// operand for conflicting accesses, so lowering it is linear in its length.
/// Asked at every node, `a + a + ... + a` was walked once per operator, and
/// ten thousand terms took 27 seconds (#1330). Counted rather than timed, so
/// a loaded machine cannot fail it.
///
/// Mutation: drop the early return in `Lowering::unsequenced`; the count is
/// in the thousands and this fails.
#[test]
fn a_chain_with_no_write_walks_no_operand() {
    let mut program = String::from("int f(int a) {\n    return a");
    for _ in 0..1_000 {
        program.push_str(" + a");
    }
    program.push_str(";\n}\n");

    super::ACCESS_WALKS.with(|walks| walks.set(0));
    let lowered = lowered(&program);
    assert_eq!(codes(&lowered), Vec::<String>::new());
    assert_eq!(super::ACCESS_WALKS.with(std::cell::Cell::get), 0);
}

/// A conflict between two parameters' lengths is placed across every
/// parameter with a length it was asked over, from the first to the last, as
/// a call's is placed on the call: there is no node that holds the lengths,
/// so the parameters holding them are the nearest thing to one (#529). The
/// parameters rather than the lengths, because a length's node leaves out the
/// brackets and parentheses it was written in, and a span from it could start
/// partway through an included parameter. Nothing else reads the end of an
/// origin, and the artifact prints only its start.
///
/// Mutation: give `conflicts` the first parameter's span alone. This fails.
#[test]
fn a_conflict_between_lengths_spans_every_parameter_with_a_length() {
    let lowered =
        lowered("int f(int *p, int a[(p = 0, 1)], int b[(p = 0, 2)]) {\n    return 0;\n}\n");
    assert_eq!(codes(&lowered), Vec::<String>::new());

    let f = function(&lowered, "f");
    let origins: Vec<_> = f
        .blocks()
        .flat_map(|block| &block.elements)
        .filter_map(|element| match element {
            Element::UnsequencedAccess {
                between: Between::Lengths,
                origin,
                ..
            } => Some(lowered.sources.snippet(origin.span()).to_owned()),
            _ => None,
        })
        .collect();
    assert_eq!(origins, ["int a[(p = 0, 1)], int b[(p = 0, 2)]"]);
}

/// A local array of constant length is an array in the IR, and its use as
/// a value is the address of its first element, C17 6.3.2.1 p3.
///
/// Mutation: lower `Type::Array` as a pointer to its element. The local is
/// no array and this fails at the first assertion. Mutation: decay a local
/// array as a copy of it. The second fails.
#[test]
fn a_local_array_decays_to_the_address_of_its_first_element() {
    let lowered = lowered("int f(void) {\n    int a[4];\n    int *p = a;\n    return 0;\n}\n");
    let f = function(&lowered, "f");
    let a = f
        .locals()
        .find(|&local| f.name_of(local).map(|span| lowered.sources.snippet(span)) == Some("a"))
        .expect("a local named `a`");
    assert!(
        matches!(
            lowered.unit.ty(f.local(a)),
            Ty::Array {
                length: safec_ir::ir::Length::Constant(4),
                ..
            }
        ),
        "{:?}",
        lowered.unit.ty(f.local(a))
    );
    let decays: Vec<&Operation> = f
        .blocks()
        .flat_map(assigns)
        .filter(|operation| {
            operation.value
                == Rvalue::Address(Place::new(a, vec![Projection::Index(Operand::Constant(0))]))
        })
        .collect();
    assert_eq!(
        decays.len(),
        1,
        "{:?}",
        f.blocks().flat_map(assigns).collect::<Vec<_>>()
    );
}

/// An array reached through a pointer decays to a copy of that pointer,
/// since the address of an array is the address of its first element, and
/// not to `Address` of the place with an index appended, which the memory
/// check reads as the address of the pointer's own local (#621).
///
/// Mutation: decay `*u` as `Address(*u + [Index(0)])`. No operation copies
/// `pa` whole and this fails.
#[test]
fn an_array_reached_through_a_pointer_decays_to_a_copy_of_the_pointer() {
    let lowered = lowered("int f(int (*pa)[3]) {\n    return (*pa)[1];\n}\n");
    let f = function(&lowered, "f");
    let pa = f.parameters().next().expect("one parameter");
    let copies = f
        .blocks()
        .flat_map(assigns)
        .filter(|operation| operation.value == Rvalue::Use(Operand::Copy(Place::local(pa))))
        .count();
    let addresses = f
        .blocks()
        .flat_map(assigns)
        .filter(|operation| matches!(operation.value, Rvalue::Address(_)))
        .count();
    assert_eq!((copies, addresses), (1, 0));
}

/// The layout the static named `name` was made with.
fn layout<'a>(lowered: &'a Lowered, name: &str) -> &'a Qualifiers {
    let id = lowered
        .unit
        .statics()
        .find(|id| lowered.unit.static_object(*id).name == name)
        .expect("a static of that name");
    &lowered.unit.static_object(id).qualifiers
}

/// A struct's pointers are laid at their members' offsets, each with its
/// own type's levels, and its own bytes are writable.
///
/// Mutation: lay every member at offset 0 in `Lowering::runs`; this
/// fails.
#[test]
fn a_struct_lays_each_pointer_at_its_member_s_offset() {
    let lowered = lowered(
        "struct S { const char *a; int n; char **b; const char *const *c; };\n\
         struct S s;\n\
         int main(void) { return 0; }\n",
    );
    let s = layout(&lowered, "s");
    assert!(!s.read_only());
    assert_eq!(
        [s.least_at(0), s.least_at(8), s.least_at(16), s.least_at(24)],
        [0b1, 0, 0b0, 0b11]
    );
}

/// A union's members are laid over the same bytes: what every reader keeps
/// is what they agree on, and what any reader keeps is what one of them
/// does.
///
/// Mutation: OR in `Qualifiers::least_at`; this fails.
#[test]
fn a_union_s_readers_agree_on_the_least_and_any_keeps_the_most() {
    let lowered = lowered(
        "union U { char *a; const char *b; };\n\
         union U u;\n\
         int main(void) { return 0; }\n",
    );
    let u = layout(&lowered, "u");
    assert_eq!((u.least_at(0), u.most_at(0)), (0, 0b1));
}

/// An array of pointers is one run however long it is, and an array of
/// arrays of pointers is still one: a table is not a run per element.
///
/// Mutation: in `Run::repeated`, never merge pointers end to end; this
/// fails.
#[test]
fn a_table_of_pointers_is_one_run() {
    let lowered = lowered(
        "const char *t[1000];\n\
         const char *grid[100][100];\n\
         int main(void) { return 0; }\n",
    );
    let t = layout(&lowered, "t");
    assert_eq!(t.entries(), 1);
    assert_eq!(
        [t.least_at(0), t.least_at(8 * 999), t.least_at(8 * 1000)],
        [1, 1, 0]
    );
    let grid = layout(&lowered, "grid");
    assert_eq!(grid.entries(), 1);
    assert_eq!(grid.least_at(8 * 9999), 1);
}

/// An array of structs lays each member's pointer once per element, at
/// the element's stride, and none between.
///
/// Mutation: take the member's own stride rather than the element's in
/// `Lowering::runs`; this fails.
#[test]
fn an_array_of_structs_lays_each_member_at_the_element_s_stride() {
    let lowered = lowered(
        "struct P { int n; const char *s; };\n\
         struct P ps[4];\n\
         int main(void) { return 0; }\n",
    );
    let ps = layout(&lowered, "ps");
    assert_eq!(
        [
            ps.least_at(8),
            ps.least_at(16),
            ps.least_at(24),
            ps.least_at(56),
            ps.least_at(64)
        ],
        [1, 0, 1, 1, 0]
    );
}

/// A `const` object's bytes are read-only, and a string literal's are
/// read-only whatever its type says (C17 6.4.5 p7).
///
/// Mutation: answer `false` for `read_only` in `Lowering::qualifiers`;
/// this fails.
#[test]
fn a_const_object_and_a_literal_are_read_only() {
    let lowered = lowered(
        "const int k = 1;\n\
         int w;\n\
         const char *p = \"abc\";\n\
         int main(void) { return 0; }\n",
    );
    assert!(layout(&lowered, "k").read_only());
    assert!(!layout(&lowered, "w").read_only());
    assert!(layout(&lowered, ".str.0").read_only());
}

/// A function pointer holds no pointer to data.
///
/// Mutation: lay a function pointer as a run in `Lowering::runs`; this
/// fails.
#[test]
fn a_function_pointer_is_no_run() {
    let lowered = lowered(
        "int (*f)(void);\n\
         int main(void) { return 0; }\n",
    );
    assert_eq!(layout(&lowered, "f").entries(), 0);
}

/// A table of pointers inside a struct, in an array of those structs, is
/// laid out once for the element, not once per pointer: what the layout
/// costs grows with the type's shape, not with its length.
///
/// Mutation: lay an array out one element at a time in `Lowering::runs`;
/// this fails.
#[test]
fn a_struct_s_table_in_an_array_is_not_laid_out_pointer_by_pointer() {
    let lowered = lowered(
        "struct S { int x; const char *t[1 << 20]; };\n\
         struct S a[2];\n\
         int main(void) { return 0; }\n",
    );
    let a = layout(&lowered, "a");
    let element = 8 + 8 * (1 << 20);
    assert!(a.entries() <= 2, "{} entries", a.entries());
    assert_eq!(
        [
            a.least_at(0),
            a.least_at(8),
            a.least_at(8 * (1 << 20)),
            a.least_at(element),
            a.least_at(element + 8),
        ],
        [0, 1, 1, 0, 1]
    );
}

/// An element holding more than one pointer is laid out at every element,
/// each pointer at its own offset in it.
///
/// Mutation: in `Run::readers_at`, ask a nested layout at `from` rather
/// than `from % stride`; this fails.
#[test]
fn an_inner_table_is_laid_out_at_every_element() {
    let lowered = lowered(
        "struct P { const char *a[2]; int n; };\n\
         struct P ps[4];\n\
         int main(void) { return 0; }\n",
    );
    let ps = layout(&lowered, "ps");
    assert_eq!(
        [
            ps.least_at(0),
            ps.least_at(8),
            ps.least_at(16),
            ps.least_at(24),
            ps.least_at(32),
            ps.least_at(80),
            ps.least_at(96),
        ],
        [1, 1, 0, 1, 1, 1, 0]
    );
}

/// A flexible array member holds as many pointers as the storage does, so
/// one far past its first is still laid out.
///
/// Mutation: count a flexible array member's elements as `1` in
/// `Lowering::runs`; this fails.
#[test]
fn a_flexible_array_member_holds_as_many_pointers_as_its_storage() {
    let lowered = lowered(
        "struct F { long n; const char *t[]; };\n\
         struct F f;\n\
         int main(void) { return 0; }\n",
    );
    assert_eq!(layout(&lowered, "f").least_at(8 + 8 * 1000), 1);
}

/// The local named `name` in `function`.
fn local_named(lowered: &Lowered, function: &Function, name: &str) -> LocalId {
    function
        .locals()
        .find(|&local| {
            function
                .name_of(local)
                .is_some_and(|span| lowered.sources.snippet(span) == name)
        })
        .expect("a local of that name")
}

/// A `const` declarator, a `const` parameter and a `const` compound
/// literal are locals the program may not modify, and a plain local is
/// one it may.
///
/// Mutation: `Qualifiers::new(false, ..)` for a declarator's local in
/// `Lowering::stmt`; this fails, where the corpus does not.
#[test]
fn a_const_local_parameter_and_compound_literal_are_read_only() {
    let lowered = lowered(
        "int f(const int k) {\n\
             const int x = 1;\n\
             int y = 2;\n\
             const int *c = &(const int){3};\n\
             return k + x + y + *c;\n\
         }\n\
         int main(void) { return f(0); }\n",
    );
    let f = function(&lowered, "f");
    let read_only = |name| f.read_only(local_named(&lowered, f, name));
    assert_eq!(
        [
            read_only("k"),
            read_only("x"),
            read_only("y"),
            read_only("c")
        ],
        [true, true, false, false]
    );
    let unnamed_read_only = f
        .locals()
        .filter(|&local| f.name_of(local).is_none() && f.read_only(local))
        .count();
    assert_eq!(unnamed_read_only, 1, "the compound literal");
}

/// A `static` in a block and an `extern` declared in one are laid out from
/// their types as a file-scope object is.
///
/// Mutation: `Qualifiers::none()` for a block's `static` or `extern` in
/// `Lowering::block_static`; this fails, where the corpus does not.
#[test]
fn a_block_s_static_and_extern_are_laid_out_from_their_types() {
    let lowered = lowered(
        "int g(void) {\n\
             static const int s = 1;\n\
             extern const char *const e;\n\
             return s + *e;\n\
         }\n\
         int main(void) { return g(); }\n",
    );
    let s = layout(&lowered, "g.s");
    let e = layout(&lowered, "e");
    assert_eq!(
        (s.read_only(), e.read_only(), e.declared()),
        (true, true, 1)
    );
}

/// A struct this compiler copies, passed by value or returned, holds the
/// pointers its type does, so a pointer to the copy is asked as one to
/// the original would be.
///
/// Mutation: `Qualifiers::none()` in `Lowering::copy_qualifiers`; this
/// fails.
#[test]
fn a_struct_copy_lays_out_the_pointers_its_type_holds() {
    let lowered = lowered(
        "struct S { int n; const char *p; };\n\
         struct S g(void);\n\
         int f(struct S s) { return s.n; }\n\
         int main(void) { struct S u = g(); return f(u); }\n",
    );
    let holding = |name| {
        let function = function(&lowered, name);
        function
            .locals()
            .filter(|&local| function.qualifiers(local).least_at(8) == 1)
            .count()
    };
    // `f`'s copy of its argument; `main`'s `u`, the call's result and the
    // argument's copy.
    assert_eq!((holding("f"), holding("main")), (1, 3));
}

/// A `const` typedef'd array's elements are `const` at the first level of
/// the pointer it decays to, as the array spelled out with `const`
/// elements is, and its bytes are read-only (C17 6.7.3 p10).
///
/// Mutation: ask the element rather than the array for an array's first
/// level in `Lowering::const_levels`; this fails, where the corpus does
/// not.
#[test]
fn a_const_typedef_d_array_s_elements_are_const_at_its_first_level() {
    let lowered = lowered(
        "typedef char *P[2];\n\
         int f(void) {\n\
             const P q;\n\
             char *const r[2];\n\
             return q[0] == r[0];\n\
         }\n\
         int main(void) { return f(); }\n",
    );
    let f = function(&lowered, "f");
    let q = local_named(&lowered, f, "q");
    let r = local_named(&lowered, f, "r");
    assert_eq!(
        (f.const_levels(q), f.read_only(q)),
        (f.const_levels(r), f.read_only(r))
    );
    assert_eq!((f.const_levels(q), f.read_only(q)), (1, true));
}
