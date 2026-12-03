//! The memory check, against IR built by hand.
//!
//! `safec_ir::memory` answers a `Finding` rather than a diagnostic so that it
//! can be read without a frontend, and this is the file that spends that. Every
//! program below is written as blocks and terminators rather than as C, so what
//! is under test is the lattice rather than the lowering: a case that goes
//! through the parser proves both at once and says which of them broke only by
//! where the diff lands.
//!
//! The corpus under `tests/cases/` holds the same shapes written
//! as C, which is the other half. Both exist because a feature guarded at
//! one stage is unguarded at every stage that
//! reads it.

use safec_ir::analysis::Conclusion;
use safec_ir::ir::{
    BinOp, Block, BlockId, Element, FuncId, Function, LocalId, Operand, Operation, Origin, Place,
    Projection, Qualifiers, Rvalue, Terminator, TranslationUnit, Ty, TyId, UnOp,
};
use safec_ir::memory::{self, Kind, LostReason, Unproven};
use safec_ir::source::{SourceMap, Span};
use safec_ir::target::Target;

/// Six call sites and the two names the check reads.
struct Names {
    free: Span,
    malloc: Span,
    function: Span,
    /// In the order they appear in the file, so `at[0]` is earlier than `at[1]`
    /// by the rule the join orders spans with.
    at: [Span; 7],
    /// What a branch's controlling expression is, where one is needed and
    /// nothing asserts on it.
    ///
    /// `Terminator::Branch` carries a span so that a dereference in a condition
    /// has somewhere to point. `a_dereference_in_a_condition_is_a_use` is the
    /// one test that reaches it, and it uses an `at` because it asserts on
    /// where the caret lands. Everywhere else the condition is a constant and
    /// the field still has to be filled, and filling it with one of `at` would
    /// read as if it were under test.
    asked: Span,
    /// A callee that is neither `free` nor `malloc`.
    ///
    /// What it is called does not matter beyond not being one of those two,
    /// and that is the whole of what makes it opaque to this check.
    helper: Span,
    /// A call site in a second file, whose offset is lower than every `at`.
    ///
    /// The one span here that is not in `t.c`, and it exists so that the rule
    /// ordering two of them can be asked which half it reads. Its file is the
    /// later of the two and its offset the earlier, so a rule comparing
    /// offsets alone answers differently from one comparing the file first.
    /// `a_join_names_the_earlier_file_before_the_earlier_offset` is the one
    /// test that uses it.
    elsewhere: Span,
}

/// A file whose bytes the check can read a callee's name out of.
///
/// The check recognises `free` and `malloc` by the text their declaration's
/// name span covers, so a test that wants one has to put the word in a file.
/// The single letters after them are call sites: `Origin` carries a span, and
/// the rule that ends the walk orders them, so two frees have to be in two
/// places for that ordering to be about anything. `helper` is last because
/// adding a word anywhere else moves every span after it.
///
/// The second file is here rather than in the one test that needs it for that
/// same reason: `elsewhere` is a call site like the others, and a test that
/// built its own file would still be spending the offsets this one hands out.
fn sources() -> (SourceMap, Names) {
    let mut map = SourceMap::new();
    let file = map.add_virtual("t.c", "free malloc f a b c d e g h i helper\n");
    let other = map.add_virtual("u.c", "j");

    let names = Names {
        free: Span::new(file, 0, 4),
        malloc: Span::new(file, 5, 11),
        function: Span::new(file, 12, 13),
        at: [
            Span::new(file, 14, 15),
            Span::new(file, 16, 17),
            Span::new(file, 18, 19),
            Span::new(file, 20, 21),
            Span::new(file, 22, 23),
            Span::new(file, 24, 25),
            Span::new(file, 28, 29),
        ],
        asked: Span::new(file, 26, 27),
        helper: Span::new(file, 30, 36),
        elsewhere: Span::new(other, 0, 1),
    };

    (map, names)
}

struct Callees {
    free: FuncId,
    malloc: FuncId,
    helper: FuncId,
}

/// The types the locals in these programs are built from.
///
/// **Three rather than one, because the check reads them now.** ADR-0030 makes
/// which operand of an addition is the pointer a question about types, so a
/// fixture that builds every local as an `int` asks what this check answers
/// where neither operand is a pointer rather than what it answers for `p + i`.
/// A local's type here is what the C program the test is written from would
/// have declared, and where no C program can be written the test says so.
struct Types {
    /// `int`, for a local holding a value rather than an address.
    int: TyId,
    /// `int *`, which is what a `malloc` in these programs answers with.
    ptr: TyId,
    /// `int **`, for a local holding the address of one of those.
    ptr_ptr: TyId,
}

/// A unit, the function under test, its types, and the callees it can name.
fn a_unit(names: &Names, parameters: usize) -> (TranslationUnit, Function, Types, Callees) {
    let mut unit = TranslationUnit::new(
        Target::from_triple("x86_64-pc-windows-msvc").expect("a known triple"),
    );
    let int = unit.push_type(Ty::INT);
    let void = unit.push_type(Ty::Void);
    let ptr = unit.push_type(Ty::Pointer(int));
    let ptr_ptr = unit.push_type(Ty::Pointer(ptr));

    let callees = Callees {
        free: unit.push_function(Function::declaration(names.free, void, [ptr])),
        malloc: unit.push_function(Function::declaration(names.malloc, ptr, [])),
        helper: unit.push_function(Function::declaration(names.helper, void, [ptr])),
    };

    // Every parameter these programs take is one they free or dereference, so
    // they are pointers. A test wanting an allocation in something that is not
    // one builds it with `malloc`, which is the shape no C frontend writes.
    let function = Function::new(names.function, int, vec![ptr; parameters]);
    (unit, function, Types { int, ptr, ptr_ptr }, callees)
}

/// `free(local);`, ending the block.
///
/// `destination: None`, which is what the IR means by a call that returns
/// nothing, and what the frontend writes for `free(p);`.
fn free(callees: &Callees, local: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![],
        terminator: Terminator::Call {
            callee: safec_ir::ir::Called::Direct(callees.free),
            arguments: vec![Operand::Copy(Place::local(local))],
            destination: None,
            then: Some(then),
            origin: Origin::Written(at),
        },
    }
}

/// `local = malloc();`, ending the block.
fn malloc(callees: &Callees, local: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![],
        terminator: Terminator::Call {
            callee: safec_ir::ir::Called::Direct(callees.malloc),
            arguments: vec![],
            destination: Some(Place::local(local)),
            then: Some(then),
            origin: Origin::Written(at),
        },
    }
}

/// `helper(local);`, ending the block.
///
/// A call this check cannot read, which is how a test makes what a local holds
/// unproven without taking the local's address. The two are not
/// interchangeable: an address taken is a standing fact about the local, so
/// `Known::reached_by` answers `Reached::Lost` for it ever after, while a call
/// marks the sites it was handed and nothing else.
fn helper(callees: &Callees, local: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![],
        terminator: Terminator::Call {
            callee: safec_ir::ir::Called::Direct(callees.helper),
            arguments: vec![Operand::Copy(Place::local(local))],
            destination: None,
            then: Some(then),
            origin: Origin::Written(at),
        },
    }
}

/// `to = from;`, in a block that falls through to `then`.
fn copy(to: LocalId, from: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Use(Operand::Copy(Place::local(from))),
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// A branch on a constant, in a block with nothing else in it.
///
/// The condition is a constant wherever what a test is about is where two
/// paths meet rather than what decides which is taken, which is every test
/// here but `a_dereference_in_a_condition_is_a_use`. `asked` is the span the
/// terminator carries for a diagnostic to point at, and nothing reaching this
/// builder asserts on it.
fn branch(then: BlockId, otherwise: BlockId, asked: Span) -> Block {
    branch_on(Operand::Constant(1), then, otherwise, asked)
}

/// The same, where what decides is worth writing out.
fn branch_on(condition: Operand, then: BlockId, otherwise: BlockId, asked: Span) -> Block {
    Block {
        elements: vec![],
        terminator: Terminator::Branch {
            condition,
            then,
            otherwise,
            origin: Origin::Written(asked),
        },
    }
}

fn returns() -> Block {
    Block {
        elements: vec![],
        terminator: Terminator::Return,
    }
}

/// The same block, with a sequence point in front of it.
///
/// Every free in these programs is its own full expression, so C17 6.8 p4
/// puts a sequence point between it and whatever comes next, and the C
/// frontend emits an [`Element::Sequenced`] at the head of the block the call
/// flows into. A free this check has not seen sequenced is not yet a proof,
/// because C17 6.5 p3 leaves the rest of a full expression unordered against
/// the call; see ADR-0022.
///
/// **So an IR built without these gets suspicions where it would have had
/// proofs.** That is the bias working rather than failing: `docs/c-family.md`
/// asks that another frontend be able to build this IR, and one that forgets
/// where C sequences should lose its certainty rather than keep it.
///
/// **The boundary *before* a free counts too, and it did not used to.** A read
/// with no marker between it and a later free is a read that free is unordered
/// against, so it is carried forwards and reported unproven, which is ADR-0023
/// and is the same bias seen from the other side. A program whose read is in a
/// statement of its own therefore needs one here as well, and a test that
/// leaves it out is asking about an IR where C has ordered nothing.
fn after_the_statement(at: Span, mut block: Block) -> Block {
    block.elements.insert(
        0,
        Element::Sequenced {
            origin: Origin::Generated(at),
        },
    );
    block
}

/// What the check concluded about one function.
fn concluded(
    mut unit: TranslationUnit,
    sources: &SourceMap,
    function: Function,
) -> Vec<memory::Finding> {
    unit.push_function(function);
    // **Without whether an access fits its object, or a pointer handed on is
    // whole**, which are second questions about the same accesses and the
    // same pointers, held by the corpus cases in
    // `tests/cases/bounds`. The programs here escape locals and move pointers
    // to make a free unproven, and each of those also makes an access
    // unknown in size, which is right and is not what these are about. See
    // ADR-0060.
    memory::findings(sources, &unit)
        .into_iter()
        .filter(|finding| {
            !matches!(
                finding.kind,
                Kind::OutsideItsObject { .. } | Kind::HandedOnNarrow { .. }
            )
        })
        .collect()
}

/// A value freed twice is proved unsafe, and both frees can be named.
///
/// The headline of `docs/safety-model.md`'s memory axis, written as IR: a
/// call to `malloc` whose result reaches two calls to `free`.
///
/// Mutation: have a `free` leave the sites it reaches alone. Nothing is
/// reported and this fails, which is the direction that matters: it is the
/// compiler going quiet about the defect it was built to find.
///
/// Mutation: report the span of the second free as the earlier one. `freed`
/// stops being the first call and this fails on that field.
#[test]
fn a_value_freed_twice_is_unsafe() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let first = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], first));
    function.fill_block(first, free(&callees, held, names.at[1], second));
    function.fill_block(
        second,
        after_the_statement(names.at[1], free(&callees, held, names.at[2], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[2], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::DoubleFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[2]);
    assert_eq!(found[0].freed, Some(names.at[1]));
    assert_eq!(found[0].made, Some(names.at[0]), "where the `malloc` was");
}

/// An allocating call handed a pointer leaves the allocation that pointer
/// names alone: `q = malloc(..); malloc(q); free(q); free(q);` is still a
/// proved double free of `q`'s allocation.
///
/// **IR built by hand**, since no C reaches it any more: the corpus case this
/// was declared `void *malloc(int *n);` to hand `malloc` a pointer, which
/// `SC0320` now refuses where the memory check runs, and a `malloc` declared as
/// the library's takes no pointer (ADR-0073 rule 1). Here `malloc` is declared
/// with no parameters, which the checks read by its row.
///
/// Mutation: have `Callee::Allocates` poison its arguments as
/// `Callee::Opaque` does. The site `q` holds becomes `Unknown` at the middle
/// call and the double free is no longer proved.
#[test]
fn an_allocating_call_handed_a_pointer_leaves_its_allocation_alone() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let handed = function.reserve_block();
    let first = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], handed));
    function.fill_block(
        handed,
        after_the_statement(
            names.at[0],
            Block {
                elements: vec![],
                terminator: Terminator::Call {
                    callee: safec_ir::ir::Called::Direct(callees.malloc),
                    arguments: vec![Operand::Copy(Place::local(held))],
                    destination: None,
                    then: Some(first),
                    origin: Origin::Written(names.at[3]),
                },
            },
        ),
    );
    function.fill_block(
        first,
        after_the_statement(names.at[3], free(&callees, held, names.at[1], second)),
    );
    function.fill_block(
        second,
        after_the_statement(names.at[1], free(&callees, held, names.at[2], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[2], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::DoubleFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[2]);
}

/// A `free` declared with another shape than the library's, `void free(int
/// n);`, is read as any call by the memory check, as by the nullability check,
/// since both ask `library::read_as_library`: two calls of it on one pointer
/// are no proved double free. **IR built by hand**, because the frontend
/// refuses such a declaration wherever this check runs (`SC0320`). See
/// ADR-0073 rule 1.
///
/// Mutation: have `Allocations::library` look the row up by name alone, as it
/// did before; the two calls are a proved double free.
#[test]
fn a_free_declared_with_another_shape_is_read_as_any_call() {
    let (sources, names) = sources();
    let (mut unit, mut function, types, callees) = a_unit(&names, 0);
    let void = unit.push_type(Ty::Void);
    let misdeclared = unit.push_function(Function::declaration(names.free, void, [types.int]));
    let callees = Callees {
        free: misdeclared,
        ..callees
    };
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let first = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], first));
    function.fill_block(first, free(&callees, held, names.at[1], second));
    function.fill_block(
        second,
        after_the_statement(names.at[1], free(&callees, held, names.at[2], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[2], returns()));

    let found = concluded(unit, &sources, function);

    assert!(
        !found
            .iter()
            .any(|finding| finding.kind == Kind::DoubleFree
                && finding.conclusion == Conclusion::Unsafe),
        "{found:?}"
    );
}

/// Freeing through a copy is the same allocation, and is proved rather than
/// suspected.
///
/// This is what keying on the allocation rather than on the local buys: both
/// locals reach the one site the `malloc` made, so the second free is an error
/// and not a warning. A check that gave each local its own answer could only
/// say it might be one.
///
/// Mutation: give a copy's destination a fresh site instead of the source's
/// sites. Nothing is reported and this fails.
#[test]
fn a_value_freed_through_a_copy_is_unsafe() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let alias = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let aliased = function.reserve_block();
    let first = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], aliased));
    function.fill_block(aliased, copy(alias, held, names.at[1], first));
    function.fill_block(first, free(&callees, alias, names.at[2], second));
    function.fill_block(
        second,
        after_the_statement(names.at[2], free(&callees, held, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].freed, Some(names.at[2]));
}

/// A parameter is an allocation site of its own.
///
/// Nothing in the function allocates, so without this there is no site to mark
/// and `void f(int *p) { free(p); free(p); }` is a double free reported by
/// nobody. That is saying safe wrongly, which `docs/safety-model.md` calls
/// the worst answer this compiler can give, and it is why the site list is
/// calls **and** parameters rather than calls alone.
///
/// Mutation: leave the parameters out of `on_entry`. Nothing is reported and
/// this fails.
#[test]
fn a_parameter_is_an_allocation_site() {
    let (sources, names) = sources();
    let (unit, mut function, _types, callees) = a_unit(&names, 1);
    let held = function.parameters().next().expect("one parameter");

    let first = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(first, free(&callees, held, names.at[0], second));
    function.fill_block(
        second,
        after_the_statement(names.at[0], free(&callees, held, names.at[1], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[1], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
}

/// Two allocations are two sites, so freeing each once says nothing.
///
/// The case the design was sent back over: a check that answered about locals
/// had to make one free poison every other pointer to stay sound, and this
/// program is what that costs. It is how a C program holding two things is
/// written every time.
///
/// Mutation: have a free move every site to freed rather than the ones its
/// arguments reach. This reports a warning on correct code and fails.
#[test]
fn two_allocations_are_two_sites() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let first_held = function.push_local(types.ptr, Qualifiers::none());
    let second_held = function.push_local(types.ptr, Qualifiers::none());

    let one = function.reserve_block();
    let two = function.reserve_block();
    let free_one = function.reserve_block();
    let free_two = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(one, malloc(&callees, first_held, names.at[0], two));
    function.fill_block(two, malloc(&callees, second_held, names.at[1], free_one));
    function.fill_block(free_one, free(&callees, first_held, names.at[2], free_two));
    function.fill_block(
        free_two,
        after_the_statement(names.at[2], free(&callees, second_held, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert!(found.is_empty(), "{found:?}");
}

/// Where two frees meet, the diagnostic names the earlier of them.
///
/// The rule ADR-0016 asked somebody to write down. It is not what makes the
/// walk end here, which `a_free_that_may_not_be_the_first_is_unproven` says;
/// it is what makes the answer the same whichever order the solver happened to
/// reach the two arms in.
///
/// Mutation: in `SiteState::joined`, keep `other`'s span rather than the
/// earlier one. `freed` becomes the second arm's call and this fails on that
/// field, with nothing else in the suite noticing.
#[test]
fn a_join_names_the_earlier_free() {
    let (sources, names) = sources();
    let (unit, mut function, _types, callees) = a_unit(&names, 1);
    let held = function.parameters().next().expect("one parameter");

    let entry = function.reserve_block();
    let first_arm = function.reserve_block();
    let second_arm = function.reserve_block();
    let joined = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(entry, branch(first_arm, second_arm, names.asked));
    // The later span is on the arm the solver reaches first, so a rule that
    // kept whichever arrived would answer differently from one that orders
    // them. Without that the test would pass under both.
    function.fill_block(first_arm, free(&callees, held, names.at[1], joined));
    function.fill_block(second_arm, free(&callees, held, names.at[0], joined));
    function.fill_block(
        joined,
        after_the_statement(names.at[1], free(&callees, held, names.at[2], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[2], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].at, names.at[2]);
    assert_eq!(found[0].freed, Some(names.at[0]), "the earlier of the two");
}

/// The same join, asked which half of the order it reads first.
///
/// The test above holds that two spans are ordered at all; this holds *by
/// what*. `earlier` compares the file before the offset, because a span
/// names its own file and two of them
/// need not share one. Nothing held that half, because every span in `t.c`
/// shares a file and a comparison of offsets alone answers those identically.
///
/// **No C program reaches this and a frontend can build it.** Without a
/// preprocessor every span in one function names the file that function was
/// written in, so the two halves can only disagree in IR built by hand.
///
/// The arm in the earlier file carries the later offset, which is the whole
/// arrangement: `at[3]` is `t.c` at 20 and `elsewhere` is `u.c` at 0.
///
/// Mutation: have `earlier` compare `start()` alone. `freed` becomes the span
/// in `u.c` and this fails on that field.
///
/// **The line has a second wrong version and this is not the test for it.**
/// Comparing the file alone leaves the two arms of a join inside one file
/// ordered by which one arrived. A line with two wrong versions is measured
/// against both: `a_use_after_two_allocations_names_no_allocation` and
/// `a_free_sequenced_on_one_arm_only_is_not_a_proof` are the two that fail
/// under it, and this one passes.
#[test]
fn a_join_names_the_earlier_file_before_the_earlier_offset() {
    let (sources, names) = sources();
    let (unit, mut function, _types, callees) = a_unit(&names, 1);
    let held = function.parameters().next().expect("one parameter");

    let entry = function.reserve_block();
    let first_arm = function.reserve_block();
    let second_arm = function.reserve_block();
    let joined = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(entry, branch(first_arm, second_arm, names.asked));
    function.fill_block(first_arm, free(&callees, held, names.at[3], joined));
    function.fill_block(second_arm, free(&callees, held, names.elsewhere, joined));
    function.fill_block(
        joined,
        after_the_statement(names.at[3], free(&callees, held, names.at[2], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[2], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].freed,
        Some(names.at[3]),
        "the earlier file, not the earlier offset"
    );
}

/// Where a local holds either of two allocations and both were freed, the
/// earlier free is the one named.
///
/// Different from `a_join_names_the_earlier_free`, which orders two spans
/// inside one site: this orders across two sites, which is a second place the
/// same rule has to be applied and which nothing else reaches. Every other case
/// that joins two allocations frees them at one call, so the two spans are
/// equal and the ordering would be about nothing.
///
/// Both allocations are freed before the branch, so both sites are freed on
/// every path. **That is what makes this an error rather than a warning**: the
/// value joins which site a local may hold separately from what is known about
/// each site, so a program that frees one allocation on each arm loses the
/// correlation between the two and comes back `Unknown`. Sound, and less than
/// a reader might expect; this shape is the one that keeps a proof.
///
/// Mutation: in `reported`, keep the last freed span rather than the earlier
/// one. This fails on `freed` and the rest of the suite does not notice.
#[test]
fn a_free_of_either_of_two_allocations_names_the_earlier() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let one = function.push_local(types.ptr, Qualifiers::none());
    let other = function.push_local(types.ptr, Qualifiers::none());

    let allocate_one = function.reserve_block();
    let allocate_two = function.reserve_block();
    let free_one = function.reserve_block();
    let free_two = function.reserve_block();
    let pick = function.reserve_block();
    let take_one = function.reserve_block();
    let take_two = function.reserve_block();
    let joined = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(
        allocate_one,
        malloc(&callees, one, names.at[0], allocate_two),
    );
    function.fill_block(allocate_two, malloc(&callees, other, names.at[1], free_one));
    function.fill_block(free_one, free(&callees, one, names.at[2], free_two));
    function.fill_block(
        free_two,
        after_the_statement(names.at[2], free(&callees, other, names.at[3], pick)),
    );

    function.fill_block(
        pick,
        after_the_statement(names.at[3], branch(take_one, take_two, names.asked)),
    );
    function.fill_block(take_one, copy(held, one, names.at[4], joined));
    function.fill_block(take_two, copy(held, other, names.at[4], joined));

    function.fill_block(joined, free(&callees, held, names.at[5], exit));
    function.fill_block(exit, after_the_statement(names.at[5], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[5]);
    assert_eq!(
        found[0].freed,
        Some(names.at[2]),
        "the earlier of the two frees"
    );
}

/// A free reaching a place where the value was not freed is neither proved nor
/// disproved.
///
/// The shape ADR-0016 measured as a hang, built to see whether this lattice has
/// the same problem. **It does not**, and that is worth a test rather than an
/// assumption: `Unknown` is a top per site, so the span that would have
/// alternated is absorbed before it can, and keeping whichever span arrived
/// leaves this passing. `a_join_names_the_earlier_free` is what holds the rule
/// that record asked for; this holds the answer.
///
/// Mutation: make `Live` joined with `Freed` answer `Freed` rather than
/// `Unknown`. Both arms then claim the program is wrong on a path where it may
/// not be, and this fails on the conclusion.
#[test]
fn a_free_that_may_not_be_the_first_is_unproven() {
    let (sources, names) = sources();
    let (unit, mut function, _types, callees) = a_unit(&names, 1);
    let held = function.parameters().next().expect("one parameter");

    let entry = function.reserve_block();
    let header = function.reserve_block();
    let first_arm = function.reserve_block();
    let second_arm = function.reserve_block();
    let joined = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(
        entry,
        Block {
            elements: vec![],
            terminator: Terminator::Goto(header),
        },
    );
    function.fill_block(header, branch(first_arm, second_arm, names.asked));
    function.fill_block(first_arm, free(&callees, held, names.at[0], joined));
    function.fill_block(second_arm, free(&callees, held, names.at[1], joined));
    function.fill_block(
        joined,
        after_the_statement(names.at[0], branch(header, exit, names.asked)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // Both arms free something the other arm may already have freed, and which
    // of them did is what the loop makes unanswerable. Two calls, two findings,
    // neither of them a claim that the program is wrong.
    assert_eq!(found.len(), 2, "{found:?}");
    assert!(
        found
            .iter()
            .all(|found| found.conclusion == Conclusion::Unknown),
        "{found:?}"
    );
}

/// `to = *through;`, in a block that falls through to `then`.
fn read(to: LocalId, through: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Use(Operand::Copy(deref(through))),
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// `*through = from;`, in a block that falls through to `then`.
fn write(through: LocalId, from: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: deref(through),
            value: Rvalue::Use(Operand::Copy(Place::local(from))),
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// `to = &of;`, in a block that falls through to `then`.
///
/// The one shape that makes a local's sites unknown: anything holding the
/// address can write a different allocation into it, and this check does not
/// follow what a pointer points at.
fn address_of(to: LocalId, of: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Address(Place::local(of)),
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// `to = &*through;`, in a block that falls through to `then`.
fn address_of_deref(to: LocalId, through: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Address(deref(through)),
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// `*local`, as a place.
fn deref(local: LocalId) -> Place {
    Place::new(local, vec![Projection::Deref])
}

/// Reading through a pointer after it was freed is proved unsafe, and reading
/// through it before is not reported at all.
///
/// Both halves in one function because the second is what stops the first from
/// being met by reporting every dereference: a check that answered `Unsafe` for
/// any `*p` would pass a test holding only the free half.
///
/// Mutation: report a dereference whose sites are all live. The first read is
/// reported too and the length assertion fails.
///
/// Mutation: answer nothing for what an `Rvalue::Use` reads. Nothing is
/// reported and this fails, which is the direction that matters.
#[test]
fn a_read_through_a_freed_pointer_is_unsafe() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let live = function.reserve_block();
    let release = function.reserve_block();
    let dangling = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], live));
    function.fill_block(live, read(value, held, names.at[1], release));
    // The read is a statement of its own, so C17 6.8 p4 orders it before the
    // free and this says so. Without it the free is unordered against the read
    // above and reports it unproven, which is the right answer to an IR that
    // has not said where C sequences and the wrong subject for this test.
    function.fill_block(
        release,
        after_the_statement(names.at[1], free(&callees, held, names.at[2], dangling)),
    );
    function.fill_block(
        dangling,
        after_the_statement(names.at[2], read(value, held, names.at[3], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[3]);
    assert_eq!(found[0].freed, Some(names.at[2]));
    assert_eq!(found[0].made, Some(names.at[0]));
}

/// So is writing through it, which is a different place in the IR.
///
/// A read puts the projection in an operand and a write puts it in the
/// operation's destination, so one rule covering both is two pieces of code,
/// and a test that only read would leave half of it unguarded. Writing is also
/// the half that corrupts the heap rather than only observing it.
///
/// Mutation: answer nothing for an operation's destination. Nothing is
/// reported and this fails.
#[test]
fn a_write_through_a_freed_pointer_is_unsafe() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let dangling = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release));
    function.fill_block(release, free(&callees, held, names.at[1], dangling));
    function.fill_block(
        dangling,
        after_the_statement(names.at[1], write(held, value, names.at[2], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[2]);
}

/// A dereference of a pointer this check follows no allocation for says
/// nothing.
///
/// The asymmetry with the free half, which answers `Unknown` for the same
/// silence. A pointer with no allocation behind it is an uninitialised pointer
/// or one into storage that is not the heap, and both are defects with checks
/// of their own that do not exist. Warning here would fire on every `*p` whose
/// pointer came from anywhere this does not follow, which is most of them.
///
/// Mutation: answer `Unknown` where a dereferenced place reaches no site, as
/// the free half does. This warns about a program it knows nothing about and
/// fails.
#[test]
fn a_dereference_of_a_pointer_with_no_allocation_says_nothing() {
    let (sources, names) = sources();
    let (unit, mut function, types, _callees) = a_unit(&names, 0);
    let value = function.push_local(types.ptr, Qualifiers::none());
    let other = function.push_local(types.int, Qualifiers::none());

    let entry = function.reserve_block();
    let exit = function.reserve_block();

    // Nothing has allocated into `value`, and the function has no parameters,
    // so it reaches no site at all rather than reaching one that is live.
    function.fill_block(entry, read(other, value, names.at[0], exit));
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert!(found.is_empty(), "{found:?}");
}

/// Taking the address of a dereference is not a dereference.
///
/// C17 6.5.3.2 p3: where the operand of `&` is the result of a unary `*`,
/// neither operator is evaluated and the result is as if both were omitted. So
/// `&*p` reads nothing through `p`, and reporting it would be a use of a freed
/// value in a program that never touched one.
///
/// **The C frontend no longer builds this**, because it applies the same clause
/// one layer up and folds `&*p` to `p`. The IR still expresses an address of a
/// projected place, another frontend may build one, and the check has to
/// answer for it, so the guard stays where the shape can still be written.
///
/// Mutation: have `Rvalue::Address` answer the place whose address is taken.
/// This reports a use and fails.
#[test]
fn taking_the_address_of_a_dereference_is_not_a_use() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let taken = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let address = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release));
    function.fill_block(release, free(&callees, held, names.at[1], address));
    function.fill_block(
        address,
        after_the_statement(
            names.at[1],
            address_of_deref(taken, held, names.at[2], exit),
        ),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert!(found.is_empty(), "{found:?}");
}

/// A use after a free on one path only is suspected rather than proved.
///
/// `docs/safety-model.md`'s middle conclusion, on this check: the program may
/// be correct and this cannot say that it is, so a policy that denies unknown
/// is what turns it into a refusal, which since ADR-0033 is every build above
/// `--safety off`.
///
/// Mutation: treat a site that is `Unknown` as freed. This becomes an error
/// about a program the check proved nothing about, which is the false-positive
/// direction, and fails on the conclusion.
#[test]
fn a_use_after_a_free_on_one_path_is_unproven() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let decide = function.reserve_block();
    let release = function.reserve_block();
    let joined = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], decide));
    function.fill_block(decide, branch(release, joined, names.asked));
    function.fill_block(release, free(&callees, held, names.at[1], joined));
    function.fill_block(
        joined,
        after_the_statement(names.at[1], read(value, held, names.at[2], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unknown);
    assert_eq!(found[0].at, names.at[2]);
    // Neither span is carried, because there is no one free that every
    // execution reaching here went through, and so no one allocation beside it.
    assert_eq!(found[0].freed, None);
    assert_eq!(found[0].made, None);
}

/// Where a use follows two allocations that were both freed, the free is named
/// and the allocation is not.
///
/// `points_to` is a may-set, so two sites both freed proves the use is unsafe
/// while proving nothing about which allocation it was. Naming one of them puts
/// a caret on a line only one path reached, and a caret in the wrong place is
/// worse than none.
///
/// Mutation: in `SiteState::joined`, keep `here`'s `made` rather than
/// collapsing two that disagree. `made` becomes the first arm's `malloc` and
/// this fails on that field. The join rather than the fold in `verdict`,
/// measured: a site is the local a call writes into, so two `malloc`s into one
/// local are one site and the two spans meet at the join. What guards the same
/// rule in the fold is the corpus case
/// `a_free_of_either_of_two_locals_names_no_allocation`, where two locals reach
/// one free and the two spans meet across two sites instead. That was
/// `a_branch_that_allocates_either_way` here until a review measured it and
/// found it holds under `made = from`, because one of its two sites is
/// `Live(None)` by the time the fold runs and the rule has nothing to do.
#[test]
fn a_use_after_two_allocations_names_no_allocation() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let decide = function.reserve_block();
    let first_arm = function.reserve_block();
    let first_free = function.reserve_block();
    let second_arm = function.reserve_block();
    let second_free = function.reserve_block();
    let joined = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(decide, branch(first_arm, second_arm, names.asked));
    function.fill_block(first_arm, malloc(&callees, held, names.at[0], first_free));
    function.fill_block(first_free, free(&callees, held, names.at[1], joined));
    function.fill_block(second_arm, malloc(&callees, held, names.at[2], second_free));
    function.fill_block(second_free, free(&callees, held, names.at[3], joined));
    function.fill_block(
        joined,
        after_the_statement(names.at[1], read(value, held, names.at[4], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].freed, Some(names.at[1]), "the earlier of the two");
    assert_eq!(found[0].made, None, "the two arms do not agree");
}

/// A free reaching one site that was freed and one the check gave up on is
/// unproven, not proved.
///
/// The other half of the rule `a_free_where_one_of_two_allocations_is_live`
/// holds. That one has a site this check proved is live; this one has a site it
/// proved nothing about, and the two have to answer the same way for the same
/// reason: `points_to` is a may-set, so what is true of one member of it is not
/// true of the value. Nothing else in the suite reaches the combination,
/// measured, because every other case that leaves a site `Unknown` leaves every
/// site the free reaches `Unknown`, and then there is no span to name and the
/// answer is the same either way.
///
/// Mutation: in `verdict`, `let proved = !live;`. This becomes an error naming
/// a free the program may never reach, and nothing else in the suite fails.
#[test]
fn a_free_where_one_site_is_unknown_is_unproven() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 1);
    let given = function.parameters().next().expect("one parameter");
    let held = function.push_local(types.ptr, Qualifiers::none());
    let either = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let decide = function.reserve_block();
    let arm = function.reserve_block();
    let from_the_arm = function.reserve_block();
    let otherwise = function.reserve_block();
    let joined = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release));
    function.fill_block(release, free(&callees, held, names.at[1], decide));
    function.fill_block(
        decide,
        after_the_statement(names.at[1], branch(arm, otherwise, names.asked)),
    );
    // One arm frees the parameter and the other does not, which is what leaves
    // its site `Unknown` where they meet.
    function.fill_block(arm, free(&callees, given, names.at[2], from_the_arm));
    function.fill_block(
        from_the_arm,
        after_the_statement(names.at[2], copy(either, given, names.at[3], joined)),
    );
    function.fill_block(otherwise, copy(either, held, names.at[4], joined));
    function.fill_block(joined, free(&callees, either, names.at[5], exit));
    function.fill_block(exit, after_the_statement(names.at[5], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].at, names.at[5]);
    assert_eq!(
        found[0].conclusion,
        Conclusion::Unknown,
        "one site was freed and the other was given up on"
    );
    assert_eq!(found[0].freed, None);
    assert_eq!(found[0].made, None);
}

/// Where one site is allocated on two arms, the join names neither.
///
/// The `Live` half of [`same`]'s rule, which its `Freed` half is guarded for by
/// `a_use_after_two_allocations_names_no_allocation`. The frontend cannot write
/// this: a site is the local a call's result lands in and each call gets its
/// own temporary, so two allocations reaching one site is a shape only IR built
/// by hand reaches. The rule answers for it anyway because the type allows it,
/// and a rule nothing exercises is a rule that is wrong the day something does.
///
/// Mutation: in `SiteState::joined`, `(Self::Live(here), Self::Live(_there)) =>
/// Self::Live(here)`. `made` becomes the first arm's `malloc` and this fails on
/// that field, with nothing else in the suite noticing.
#[test]
fn a_site_allocated_on_two_arms_names_no_allocation() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let decide = function.reserve_block();
    let first_arm = function.reserve_block();
    let second_arm = function.reserve_block();
    let joined = function.reserve_block();
    let again = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(decide, branch(first_arm, second_arm, names.asked));
    // One local, two calls, so one site carrying two origins where they meet.
    function.fill_block(first_arm, malloc(&callees, held, names.at[0], joined));
    function.fill_block(second_arm, malloc(&callees, held, names.at[1], joined));
    function.fill_block(joined, free(&callees, held, names.at[2], again));
    function.fill_block(
        again,
        after_the_statement(names.at[2], free(&callees, held, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].freed, Some(names.at[2]));
    assert_eq!(found[0].made, None, "the two arms do not agree");
}

/// Freeing a site twice does not lose where it was allocated.
///
/// The transfer rewrites a site's state at every free, so the second one reads
/// the state the first wrote. Taking `made` from a `Freed` as well as from a
/// `Live` is what keeps the third thing to reach that site able to name the
/// allocation, and nothing reached a site three times until this.
///
/// Mutation: in the `Callee::Frees` arm, `SiteState::Freed { .. } => None`.
/// The use loses its `allocated here` and this fails on `made`.
#[test]
fn a_second_free_keeps_where_the_allocation_was() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let again = function.reserve_block();
    let dangling = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release));
    function.fill_block(release, free(&callees, held, names.at[1], again));
    function.fill_block(
        again,
        after_the_statement(names.at[1], free(&callees, held, names.at[2], dangling)),
    );
    function.fill_block(
        dangling,
        after_the_statement(names.at[2], read(value, held, names.at[3], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // The second free is one finding and the read after it is the other.
    assert_eq!(found.len(), 2, "{found:?}");
    let used = found
        .iter()
        .find(|finding| finding.kind == Kind::UseAfterFree)
        .expect("the read is reported");
    assert_eq!(used.at, names.at[3]);
    assert_eq!(used.made, Some(names.at[0]), "still the `malloc`");
}

/// A dereference in a controlling expression is a use, read out of the
/// terminator rather than out of an element.
///
/// The corpus holds this shape written as C, four times over, because four
/// lowering paths reach it. This holds the half that belongs to this crate: a
/// condition that is a place with a projection is read from the branch's own
/// `Origin`, with no frontend between. Both exist because a feature guarded
/// at one stage is unguarded at every stage that reads it, and a review found
/// this one missing: every other condition
/// in this file is a constant, so the arm was exercised only through the
/// corpus, which proves the lowering and the check at once and says which of
/// them broke only by where the diff lands.
///
/// Mutation: answer `None` for a `Branch` in `dereferenced_in_terminator`.
/// This fails, and so does every corpus case with a dereference in a condition.
#[test]
fn a_dereference_in_a_condition_is_a_use() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let decide = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release));
    function.fill_block(release, free(&callees, held, names.at[1], decide));
    // Both arms go to the same block: what is under test is the condition, and
    // where control goes afterwards is not part of it.
    function.fill_block(
        decide,
        after_the_statement(
            names.at[1],
            branch_on(Operand::Copy(deref(held)), exit, exit, names.at[2]),
        ),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[2], "the controlling expression");
    assert_eq!(found[0].freed, Some(names.at[1]));
    assert_eq!(found[0].made, Some(names.at[0]));
}

/// `*local;`, in a block that falls through to `then`.
fn evaluate(local: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Evaluate {
            place: deref(local),
            origin: Origin::Written(at),
        }],
        terminator: Terminator::Goto(then),
    }
}

/// A place evaluated for its side effects is a use.
///
/// The corpus holds this written as C six times over, because six spellings
/// reach it. This holds the half that belongs to this crate: an element saying
/// a place was evaluated is read by the check with no frontend between, and a
/// corpus case proves the lowering and the check at once and says which of them
/// broke only by where the diff lands. Both exist because a feature guarded
/// at one stage is unguarded at every stage that reads it, and a review of the
/// sibling found this half missing.
///
/// Mutation: answer `None` for an `Element::Evaluate` in
/// `dereferenced_in_element`. This fails, and so does every corpus case that
/// throws a dereference away.
#[test]
fn a_place_evaluated_for_nothing_is_a_use() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let discarded = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release));
    function.fill_block(release, free(&callees, held, names.at[1], discarded));
    function.fill_block(
        discarded,
        after_the_statement(names.at[1], evaluate(held, names.at[2], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[2]);
    assert_eq!(found[0].freed, Some(names.at[1]));
    assert_eq!(found[0].made, Some(names.at[0]));
}

/// Evaluating a place moves no site, so a free after one is still the first.
///
/// The transfer moves nothing for this element and that is the answer rather
/// than an omission: evaluating a place writes nowhere. What it does do is
/// record the read, which every element does and which the marker below orders
/// before the frees. Nothing else in the suite reaches the arm, because every
/// other test that builds one is about what the element is read for rather than
/// about what it does to the sites.
///
/// Mutation: have the transfer clear the sites of the place it evaluates, which
/// is what an arm written by copying its neighbour would do. The free stops
/// reaching a site, the double free is not found, and this fails.
#[test]
fn evaluating_a_place_moves_no_site() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let discarded = function.reserve_block();
    let first = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], discarded));
    function.fill_block(discarded, evaluate(held, names.at[1], first));
    // `*p;` is a statement, so the read is ordered before the first free. See
    // `after_the_statement`, whose doc comment says what leaving it out asks
    // about instead.
    function.fill_block(
        first,
        after_the_statement(names.at[1], free(&callees, held, names.at[2], second)),
    );
    function.fill_block(
        second,
        after_the_statement(names.at[2], free(&callees, held, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::DoubleFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].freed, Some(names.at[2]));
    assert_eq!(
        found[0].made,
        Some(names.at[0]),
        "the evaluation lost nothing"
    );
}

/// A proof at a caret replaces the suspicion already standing there.
///
/// **Two dereferences of one place can share a caret**, as both operands of a
/// `&&` or a `||` did in the C lowering until #147 and the two arms of a `?:`
/// still do, and `used` collapses such
/// a pair into one report. Which
/// of the two survives is the question: the first read here is unproven,
/// because a call this check cannot read was handed the pointer and may have
/// freed it, and the second is proved, because a `free` writes `Freed` over an
/// unknown site. Keeping the first was a warning and exit 0 on a use of a freed
/// value this check had proved.
///
/// **The call is what makes the first read unproven, and an address taken
/// would not do.** It was written that way until `Known::reached_by` landed:
/// an address taken is a standing fact about the local, so both reads answer
/// `Reached::Lost` and there is no proof left to replace the suspicion with.
/// A call marks the sites it was handed, and a later `free` writes over them.
///
/// **Written as IR rather than as C on purpose.** The C that reaches this does
/// so only through a span wider than its operand: both operands of a `||` had
/// the whole expression's until #147 narrowed them, and the arms of a `?:`
/// still have the whole conditional's, which
/// `a_proof_in_one_arm_of_a_conditional_replaces_a_suspicion_in_the_other`
/// holds. A guard a caret-precision change can retire is not a guard for a rule
/// about what this check is allowed to be silent about, and `docs/c-family.md`
/// asks that another frontend be able to build this IR with no C frontend
/// present.
///
/// **An unrelated report comes first on purpose.** What `said` carries for a
/// caret is where in `concluded` the report standing there is, which is not the
/// caret's own position in `said`: anything reported before the pair sits
/// between the two numbers. The double free of `other` is that anything, and
/// without it both numbers are zero and taking the wrong one is invisible.
///
/// Mutation: have `supersedes` answer `false` for `(Unknown, Unsafe)`. The
/// conclusion stays `Unknown` and this fails.
///
/// Mutation: read the position in `said` rather than the index it carries,
/// `let index = standing;`. The proof overwrites the double free of `other`
/// instead of the suspicion, so a finding is destroyed and this fails on the
/// length.
#[test]
fn a_proof_replaces_the_suspicion_at_one_caret() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let other = function.push_local(types.ptr, Qualifiers::none());
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate_other = function.reserve_block();
    let release_other = function.reserve_block();
    let again = function.reserve_block();
    let allocate = function.reserve_block();
    let handed = function.reserve_block();
    let suspect = function.reserve_block();
    let release = function.reserve_block();
    let proof = function.reserve_block();
    let exit = function.reserve_block();

    // A defect of its own, reported before the pair below and nothing to do
    // with it. It is here so that the report standing at the pair's caret is
    // not the first thing in `concluded`.
    function.fill_block(
        allocate_other,
        malloc(&callees, other, names.at[0], release_other),
    );
    function.fill_block(release_other, free(&callees, other, names.at[1], again));
    function.fill_block(
        again,
        after_the_statement(names.at[1], free(&callees, other, names.at[2], allocate)),
    );

    function.fill_block(
        allocate,
        after_the_statement(names.at[2], malloc(&callees, held, names.at[3], handed)),
    );
    function.fill_block(handed, helper(&callees, held, names.at[4], suspect));
    // A statement of its own, so that what `helper` was handed is not carried
    // to the free below as well: without the marker the two calls are one full
    // expression, which is a fourth finding about a different question.
    function.fill_block(
        suspect,
        after_the_statement(names.at[4], read(value, held, names.at[5], release)),
    );
    function.fill_block(release, free(&callees, held, names.at[6], proof));
    // The same span as the unproven read, which is what makes the two one
    // report and is the whole of what this test is about.
    function.fill_block(
        proof,
        after_the_statement(names.at[6], read(value, held, names.at[5], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // Three, and the first has to survive untouched. Freeing a site nothing
    // can prove anything about is itself a `DoubleFree` this check cannot rule
    // out, which is the third; that is correct and is not what this test is
    // for, and asserting on it rather than filtering it away is what says so.
    assert_eq!(found.len(), 3, "{found:?}");

    assert_eq!(found[0].kind, Kind::DoubleFree, "not the one replaced");
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[2]);

    assert_eq!(found[1].kind, Kind::UseAfterFree);
    assert_eq!(
        found[1].conclusion,
        Conclusion::Unsafe,
        "the proof survives"
    );
    assert_eq!(found[1].at, names.at[5], "one caret, not two");
    assert_eq!(found[1].freed, Some(names.at[6]));
    assert_eq!(
        found[1].made, None,
        "the call lost where the allocation came from"
    );

    assert_eq!(found[2].kind, Kind::DoubleFree);
    assert_eq!(found[2].conclusion, Conclusion::Unknown);
    assert_eq!(found[2].at, names.at[6]);
}

/// A suspicion does not displace the proof already standing at a caret.
///
/// The other direction of the same rule, and the one a collapse gets wrong by
/// replacing whenever the pair disagrees rather than only when the new report
/// proves what the standing one could not. Both are written because a rule
/// that collapses two disagreeing values has
/// two mutations, and a case that reaches one of them says nothing about the
/// other.
///
/// Mutation: have `supersedes` answer `true` for `(Unsafe, Unknown)`. The
/// conclusion drops to `Unknown` and the spans it carries go with it, so this
/// fails three times over.
#[test]
fn a_suspicion_does_not_displace_the_proof_at_one_caret() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let escape = function.push_local(types.ptr_ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let proof = function.reserve_block();
    let escaped = function.reserve_block();
    let suspect = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release));
    function.fill_block(release, free(&callees, held, names.at[1], proof));
    function.fill_block(
        proof,
        after_the_statement(names.at[1], read(value, held, names.at[2], escaped)),
    );
    function.fill_block(escaped, address_of(escape, held, names.at[3], suspect));
    function.fill_block(suspect, read(value, held, names.at[2], exit));
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe, "the proof stands");
    assert_eq!(found[0].at, names.at[2]);
    assert_eq!(found[0].freed, Some(names.at[1]), "and keeps its spans");
    assert_eq!(found[0].made, Some(names.at[0]));
}

/// Two proofs at one caret name the earlier free, not the one the walk met
/// first.
///
/// The rule `a_join_names_the_earlier_free` holds at a join, held where two
/// reports meet at one caret instead. Each read follows a free of its own
/// allocation: `held` is given a second one between them, because a free of a
/// site already freed keeps the first free rather than writing its own, so one
/// site could never make the two proofs name different frees. **The later span
/// is on the free the walk reaches first**, which is what separates "the
/// earlier free" from "the report that arrived first": keeping the standing
/// report fails this test and no corpus case, so nothing else tells the two
/// apart, and without this order the test would pass under both.
///
/// Mutation: have `supersedes` answer `false` for `(Some(_), Some(_))`,
/// keeping the standing report. `freed` is `at[5]` and this fails on it.
///
/// Mutation: keep the later of the two, `earlier(standing, new) == standing`.
/// The same.
#[test]
fn two_proofs_at_one_caret_name_the_earlier_free() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let release_late = function.reserve_block();
    let first_read = function.reserve_block();
    let reallocate = function.reserve_block();
    let release_early = function.reserve_block();
    let second_read = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], release_late));
    function.fill_block(
        release_late,
        after_the_statement(names.at[0], free(&callees, held, names.at[5], first_read)),
    );
    function.fill_block(
        first_read,
        after_the_statement(names.at[5], read(value, held, names.at[3], reallocate)),
    );
    function.fill_block(
        reallocate,
        after_the_statement(
            names.at[3],
            malloc(&callees, held, names.at[2], release_early),
        ),
    );
    function.fill_block(
        release_early,
        after_the_statement(names.at[2], free(&callees, held, names.at[1], second_read)),
    );
    // The same span as the first read, which is what makes the two one report.
    function.fill_block(
        second_read,
        after_the_statement(names.at[1], read(value, held, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[3], "one caret, not two");
    assert_eq!(found[0].freed, Some(names.at[1]), "the earlier of the two");
    assert_eq!(found[0].made, Some(names.at[2]), "and its own allocation");
}

/// `to = from + by;`, in a block that falls through to `then`.
///
/// The addition in a local of its own, which is the shape the C frontend
/// builds for a subscript whose offset is not zero. At zero it builds nothing:
/// see [`an_unfolded_zero_offset_is_followed_as_an_offset_that_may_be_zero`].
fn stepped_by(to: LocalId, from: LocalId, by: i128, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Binary {
                op: BinOp::Add,
                lhs: Operand::Copy(Place::local(from)),
                rhs: Operand::Constant(by),
            },
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// `to = lhs + rhs;`, in a block that falls through to `then`.
///
/// The same addition with a local on both sides rather than a constant on one,
/// which is what asks which of the two contributed. The four tests it serves
/// are shapes this frontend cannot write, and they are not one kind of thing:
/// an addition of two pointers is a constraint violation under C17 6.5.6 p2,
/// while `i[p]` is valid C that this frontend refuses anyway. It answers
/// `SC0304` for both. See ADR-0030.
fn summed(to: LocalId, lhs: LocalId, rhs: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Binary {
                op: BinOp::Add,
                lhs: Operand::Copy(Place::local(lhs)),
                rhs: Operand::Copy(Place::local(rhs)),
            },
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// An offset of zero that survived into the IR is followed, as an offset that
/// may be zero.
///
/// **A boundary that closed, and which way it closed.** This test held that
/// the program below, a use after free, answered nothing under every flag,
/// because every pointer arithmetic dropped the edge to a local and a zero the
/// frontend did not fold was arithmetic like any other. It said a check taught
/// to read the zero would fail it, and that whoever did so should say which
/// of the two ways it went: this is that one. An edge now survives arithmetic
/// whose offset this check cannot read, since C17 6.5.6 p8 lets such a pointer
/// be the local itself, and `offset_of` reads a literal zero as such an offset
/// rather than assuming it moved. See ADR-0019.
///
/// The fold ADR-0021 asks of a frontend still stands: it is what keeps `pp[0]`
/// and `*pp` one shape for every other reader; this report is the one the
/// folded program, `*pp = q;`, gets. Mutation: have
/// `Held::moved_by_arithmetic` empty the edge whatever the offset; this finds
/// nothing again.
#[test]
fn an_unfolded_zero_offset_is_followed_as_an_offset_that_may_be_zero() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let p = function.push_local(types.ptr, Qualifiers::none());
    let q = function.push_local(types.ptr, Qualifiers::none());
    let pp = function.push_local(types.ptr_ptr, Qualifiers::none());
    let stepped = function.push_local(types.ptr_ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let alias = function.reserve_block();
    let unfolded = function.reserve_block();
    let store = function.reserve_block();
    let release = function.reserve_block();
    let after = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, q, names.at[0], alias));
    function.fill_block(alias, address_of(pp, p, names.at[1], unfolded));
    // The addition the lowering folds away, written out.
    function.fill_block(unfolded, stepped_by(stepped, pp, 0, names.at[2], store));
    function.fill_block(store, write(stepped, q, names.at[3], release));
    function.fill_block(release, free(&callees, q, names.at[4], after));
    function.fill_block(
        after,
        after_the_statement(names.at[4], read(value, p, names.at[5], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // One `UseAfterFree`, unproven: the write through `stepped` lands in `p`
    // by union, since the edge it kept is a may-write, and `p`'s address
    // escaped, which ADR-0017 keeps out of a proof. Written `*pp = q;`, the
    // same program is the same report.
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unknown, "{found:?}");
}

/// `*through = from + by;`, ending the block.
///
/// The arithmetic written straight into a place, which the C frontend never
/// builds: it puts the addition in a temporary and copies it out, so the write
/// it emits is a copy. `docs/c-family.md` asks that another frontend be able to
/// build this IR, and this is the shape one would.
fn offset_into(through: LocalId, from: LocalId, by: i128, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: deref(through),
            value: Rvalue::Binary {
                op: BinOp::Add,
                lhs: Operand::Copy(Place::local(from)),
                rhs: Operand::Constant(by),
            },
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// An offset that moves the pointer does not carry where a write through it
/// lands.
///
/// **The one place this question is asked that no C program reaches.** `*pp =
/// qq + 7;` puts a pointer seven past `z` into `p`, and a later write through
/// `p` is asked whether it lands in `z`. Only a hand-built IR reaches this
/// arm, so the arm one level up and this one agreeing is held here.
///
/// **Observed through `q` rather than through `z`.** `z` had its address
/// taken, so ADR-0017 answers `Reached::Lost` for it wherever a report is
/// made and it can never be the subject of a proof; a test that asked about
/// `z` could not tell the two answers apart. `q` escaped nowhere, so what it
/// holds is provable, and the edge kept is what puts `q`'s allocation into
/// `z` for `free(z)` to take.
///
/// **Seven past `z` may be `z`, read as an array of one, and so `z` is lost**
/// (#647): the edge survives a known move for every local, so `free(z)` may
/// free what `q` holds, and both it and the read through `q` are doubts. A
/// proof either way would be about an allocation nothing put in `z`.
///
/// Mutation: leave a local that is not an array, written through a pointer
/// that reached it only by that rule, unmarked. `*q` is then a proved use
/// after free, and this fails on the conclusion.
#[test]
fn an_offset_that_moves_the_pointer_proves_no_use_after_free() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let z = function.push_local(types.ptr, Qualifiers::none());
    let p = function.push_local(types.ptr, Qualifiers::none());
    let q = function.push_local(types.ptr, Qualifiers::none());
    let pp = function.push_local(types.ptr_ptr, Qualifiers::none());
    let qq = function.push_local(types.ptr_ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let hold = function.reserve_block();
    let alias = function.reserve_block();
    let offset = function.reserve_block();
    let allocate = function.reserve_block();
    let store = function.reserve_block();
    let release = function.reserve_block();
    let after = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(hold, address_of(qq, z, names.at[0], alias));
    function.fill_block(alias, address_of(pp, p, names.at[1], offset));
    // Seven past `z`, which is not `z`.
    function.fill_block(offset, offset_into(pp, qq, 7, names.at[2], allocate));
    function.fill_block(allocate, malloc(&callees, q, names.at[3], store));
    function.fill_block(store, write(p, q, names.at[4], release));
    function.fill_block(release, free(&callees, z, names.at[5], after));
    function.fill_block(
        after,
        after_the_statement(names.at[5], read(value, q, names.at[6], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // Nothing here is proved: `free(z)` frees something this check was not
    // following, and may be what `q` holds, so the read through `q` is a
    // doubt too. A read of `z` at the free is about the read and not about
    // this question (#640), and so is the doubt that the write through `p`
    // left part of a pointer in it (#1123).
    let found: Vec<_> = found
        .into_iter()
        .filter(|finding| {
            !matches!(
                finding.kind,
                Kind::IndeterminateLocal | Kind::PartOfAPointer { .. }
            )
        })
        .collect();
    assert!(!found.is_empty(), "{found:?}");
    for finding in &found {
        assert_eq!(finding.conclusion, Conclusion::Unknown, "{found:?}");
    }
    assert_eq!(found[0].kind, Kind::DoubleFree, "{found:?}");
    assert_eq!(found[0].at, names.at[5]);
}

/// Two pointer operands both contributed, so the proof about the set goes.
///
/// ADR-0024's rule, in the one shape that still reaches it. The proof
/// `free(q)` leaves on a two-site `q` says that freeing `q` again takes the
/// same member; `q + r` may be `r`'s value instead, so freeing *that* again
/// proves nothing. ADR-0030 is why the corpus cannot hold this any more: the
/// case that used to was `q + i` with `i` a parameter, and an integer operand
/// no longer contributes, while `q + r` is refused by the type check as
/// `error[SC0306]`, the constraint C17 6.5.6 p2 puts on it.
///
/// **Two allocations into two locals, joined into one, and that is the whole
/// arrangement.** A site is named by the local a `malloc` wrote into, which is
/// ADR-0018, so allocating twice into `q` gives one site rather than two and
/// the free is then an ordinary free of a single member. Measured that way
/// first: this test passed under its own mutation, because a set whose only
/// member was freed proves the second free without any help from the proof.
///
/// `r` holds nothing at all, which is deliberate: what drops the proof is that
/// a second operand contributed, not what it contributed. A reader tempted to
/// write the rule as "the set grew" has to answer for this program, whose set
/// gains no site.
///
/// Mutation: in `built_from`, restore the proof whenever any operand carries
/// one, by reading the first of them rather than the only one. The free below
/// becomes `Conclusion::Unsafe` and this fails on that field.
#[test]
fn an_offset_by_a_second_pointer_loses_the_proof() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let one = function.push_local(types.ptr, Qualifiers::none());
    let other = function.push_local(types.ptr, Qualifiers::none());
    let q = function.push_local(types.ptr, Qualifiers::none());
    let r = function.push_local(types.ptr, Qualifiers::none());
    let p = function.push_local(types.ptr, Qualifiers::none());

    let allocate_one = function.reserve_block();
    let allocate_two = function.reserve_block();
    let pick = function.reserve_block();
    let take_one = function.reserve_block();
    let take_two = function.reserve_block();
    let release = function.reserve_block();
    let offset = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(
        allocate_one,
        malloc(&callees, one, names.at[0], allocate_two),
    );
    function.fill_block(allocate_two, malloc(&callees, other, names.at[1], pick));
    function.fill_block(pick, branch(take_one, take_two, names.asked));
    function.fill_block(take_one, copy(q, one, names.at[2], release));
    function.fill_block(take_two, copy(q, other, names.at[2], release));

    function.fill_block(release, free(&callees, q, names.at[3], offset));
    function.fill_block(
        offset,
        after_the_statement(names.at[3], summed(p, q, r, names.at[4], second)),
    );
    function.fill_block(second, free(&callees, p, names.at[5], exit));
    function.fill_block(exit, after_the_statement(names.at[5], returns()));

    let found = concluded(unit, &sources, function);

    // The second is ADR-0036's and not this test's subject: `q + r` is not an
    // offset this check can evaluate.
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].kind, Kind::DoubleFree);
    assert_eq!(
        found[0].conclusion,
        Conclusion::Unknown,
        "the proof does not survive a second operand"
    );
    assert_eq!(found[0].at, names.at[5]);
    assert_eq!(found[1].kind, Kind::InteriorFree);
    assert_eq!(found[1].unproven, Some(Unproven::Offset));
}

/// `to = lhs op rhs;`, in a block that falls through to `then`.
///
/// For the operations ADR-0036 has to answer for and the C frontend never
/// builds on a pointer: C17 6.5.5 p2 gives `*` arithmetic operands only, and
/// 6.5.6 p3 allows a pointer only on the left of a `-`.
fn operated(to: LocalId, op: BinOp, [lhs, rhs]: [Operand; 2], at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Binary { op, lhs, rhs },
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// What `free` is handed after `operation` builds `moved` out of an
/// allocation: an allocation, then the operation, then the free.
fn freed_after(
    operation: impl FnOnce(LocalId, LocalId, Span, BlockId) -> Block,
) -> Vec<memory::Finding> {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let p = function.push_local(types.ptr, Qualifiers::none());
    let moved = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let operate = function.reserve_block();
    let release = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, p, names.at[0], operate));
    function.fill_block(operate, operation(moved, p, names.at[1], release));
    function.fill_block(release, free(&callees, moved, names.at[2], exit));
    function.fill_block(exit, after_the_statement(names.at[2], returns()));

    concluded(unit, &sources, function)
}

/// A pointer scaled by a constant is not proved to be off the start.
///
/// `p * 2` is not pointer arithmetic, so C17 6.5.6 p8 says nothing about where
/// it points and a constant beside it proves nothing. Only `+` and `-` move a
/// pointer by a distance this check can read. See ADR-0036.
///
/// Mutation: in `memory/built.rs::offset_of`, accept any operator beside a
/// non-zero constant. The free becomes `Conclusion::Unsafe` and this fails on
/// that field.
#[test]
fn a_pointer_scaled_by_a_constant_is_not_proved_to_be_off_the_start() {
    let found = freed_after(|to, p, at, then| {
        operated(
            to,
            BinOp::Mul,
            [Operand::Copy(Place::local(p)), Operand::Constant(2)],
            at,
            then,
        )
    });

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::InteriorFree);
    assert_eq!(found[0].conclusion, Conclusion::Unknown);
    assert_eq!(found[0].unproven, Some(Unproven::Offset));
}

/// A pointer plus a literal zero is at its start, and its free is no
/// interior free.
///
/// ADR-0021 folds `p + 0` away where the C frontend builds the IR, so no C
/// program reaches this, and `docs/c-family.md` records that nothing enforces
/// the fold. An IR from a frontend that skipped it hands the check this shape,
/// and reading the constant is what keeps a zero from being taken for a move.
/// Since the distance is counted (ADR-0092 rule 1, #703), a zero moves the
/// pointer no bytes, so it is at its start; before, it was `Unknown`, a
/// suspicion the reader could see. Taking the constant for a move would be a
/// false proof. See ADR-0036.
///
/// Named `a_pointer_plus_a_literal_zero_is_not_proved_to_be_off_the_start`
/// until #703, the name ADR-0036's Confirmation gives it.
///
/// Mutation: in `memory/built.rs::offset_of`, answer `At::Moved` for a
/// distance of zero. The free becomes an `InteriorFree` that is
/// `Conclusion::Unsafe`, and this fails.
#[test]
fn a_pointer_plus_a_literal_zero_is_at_its_start() {
    let found = freed_after(|to, p, at, then| stepped_by(to, p, 0, at, then));

    assert!(
        found
            .iter()
            .all(|finding| finding.kind != Kind::InteriorFree),
        "{found:?}"
    );
}

/// A pointer subtracted from a constant is not proved to be off the start.
///
/// C17 6.5.6 p3 allows a pointer only on the left of a `-`, so `1 - p` is not
/// `p` moved by one, and p8, which is about an integer added to or subtracted
/// from a pointer, says nothing about where it points. `+` is the
/// operator either side of which the pointer may stand. See ADR-0036.
///
/// Mutation: in `memory/built.rs::offset_of`, let `-` take its constant on
/// either side, the way `+` does. The free becomes `Conclusion::Unsafe` and
/// this fails on that field.
#[test]
fn a_pointer_subtracted_from_a_constant_is_not_proved_to_be_off_the_start() {
    let found = freed_after(|to, p, at, then| {
        operated(
            to,
            BinOp::Sub,
            [Operand::Constant(1), Operand::Copy(Place::local(p))],
            at,
            then,
        )
    });

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::InteriorFree);
    assert_eq!(found[0].conclusion, Conclusion::Unknown);
    assert_eq!(found[0].unproven, Some(Unproven::Offset));
}

/// An index that is itself a freed pointer is a site the result still reaches.
///
/// **The direction narrowing a may-set can be wrong in.** ADR-0030 drops the
/// operands the types say did not contribute, and what that must never drop is
/// a site that mattered: here both operands are pointers, so both contribute,
/// and the second of them is the freed one. A rule that kept the first alone
/// would answer nothing about a read through the result.
///
/// Unproven rather than proved, because the other operand's site is live and
/// the result may be either. What is under test is that it is reported at all.
///
/// **Not a subscript, and not C.** C17 6.5.2.1 p1 requires one operand of `[]`
/// to have integer type, so `q[r]` over two pointers is a constraint violation
/// rather than a spelling this check has to answer for, and so is the `q + r`
/// below it under 6.5.6 p2. `safec-c`'s type check refuses both as the
/// program's fault, `error[SC0306]`, so no corpus case can reach this shape.
///
/// Mutation: in `built_from`, take the left operand rather than the ones the
/// types say are pointers. The read reaches only the live site, nothing is
/// reported, and this fails on the length.
#[test]
fn an_index_that_is_a_freed_pointer_is_still_reached() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let base = function.push_local(types.ptr, Qualifiers::none());
    let freed = function.push_local(types.ptr, Qualifiers::none());
    let element = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let allocate_other = function.reserve_block();
    let release = function.reserve_block();
    let subscript = function.reserve_block();
    let dangling = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(
        allocate,
        malloc(&callees, base, names.at[0], allocate_other),
    );
    function.fill_block(
        allocate_other,
        malloc(&callees, freed, names.at[1], release),
    );
    function.fill_block(release, free(&callees, freed, names.at[2], subscript));
    function.fill_block(
        subscript,
        after_the_statement(
            names.at[2],
            summed(element, base, freed, names.at[3], dangling),
        ),
    );
    function.fill_block(dangling, read(value, element, names.at[4], exit));
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(
        found[0].conclusion,
        Conclusion::Unknown,
        "the result may be the live one"
    );
    assert_eq!(found[0].at, names.at[4]);
}

/// The pointer operand is followed whichever side it is written on.
///
/// C17 6.5.2.1 p2 defines `E1[E2]` as `(*((E1)+(E2)))`, which makes `i[p]` and
/// `p[i]` one program. A rule that took the left operand would answer about the
/// index in one of them, and the answer it would give is silence.
///
/// **Hand-built, though the frontend now reads `i[p]`.** It refused `i[p]`
/// when this test was written, and `safec` now accepts it as `clang -std=c17
/// -pedantic-errors` does. The test stays because it holds the rule in
/// `built_from` directly, below anything the lowering decides about which
/// operand it hands over.
///
/// Mutation: in `built_from`, take the left operand rather than the ones the
/// types say are pointers. The read below reaches no site, nothing at all is
/// reported, and this fails on the length, which is the direction that matters.
#[test]
fn an_index_written_on_the_left_still_carries_the_pointer() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let p = function.push_local(types.ptr, Qualifiers::none());
    let index = function.push_local(types.int, Qualifiers::none());
    let element = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let subscript = function.reserve_block();
    let dangling = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, p, names.at[0], release));
    function.fill_block(release, free(&callees, p, names.at[1], subscript));
    function.fill_block(
        subscript,
        after_the_statement(
            names.at[1],
            summed(element, index, p, names.at[2], dangling),
        ),
    );
    function.fill_block(dangling, read(value, element, names.at[3], exit));
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[3]);
    assert_eq!(found[0].freed, Some(names.at[1]));
    assert_eq!(found[0].made, Some(names.at[0]));
}

/// An allocation in a local declared `int` is dropped beside a pointer.
///
/// **The boundary, and it is a silence.** ADR-0030 reads a local's declared
/// type to tell the pointer operand of an addition from the integer beside it,
/// and drops the integer, so a well-formed safety IR has to declare a local
/// that may hold an allocation as a pointer. `docs/c-family.md` carries that
/// requirement, beside the three others nothing enforces at the boundary.
///
/// This is what breaking it costs: **nothing is reported at all**, under every
/// flag, about a use after free. Not a suspicion, which is what an IR missing
/// a sequence point gets; the whole finding. That is saying safe wrongly,
/// which `docs/safety-model.md` calls the worst answer this compiler can give,
/// and it is here so that the day the requirement is
/// enforced, or the day the rule stops needing it, a named test says so rather
/// than passing quietly.
///
/// Two shapes in this tree broke the requirement and neither was a cast: #204,
/// the lowering's own compound-assignment temporary, and #205, an initializer
/// that was not checked against the assignment constraint. Both are fixed, and
/// so is a third, #226, a compound assignment whose constraints nothing
/// checked. A fourth is not: nothing checks a binary operator's operands, so
/// `i = p * 1` builds this shape from C source in silence (#236). That, and a
/// type error not stopping a run before this check does, are why this test
/// says `is dropped` rather than `cannot happen`.
///
/// Mutation: none from inside this file, for the reason
/// `an_unfolded_zero_offset_is_followed_as_an_offset_that_may_be_zero` gives about
/// its own boundary. What this holds is the absence of an answer. Making the
/// filter keep an operand that carries a site, whatever its type, turns this
/// into a report and fails it.
#[test]
fn an_allocation_in_a_local_declared_int_is_dropped_beside_a_pointer() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    // The requirement this program breaks: a `malloc` into a local that is not
    // a pointer. No conforming C reaches it through this frontend today; #236
    // is the hole that does, and a hand-built unit needs no hole.
    let holder = function.push_local(types.int, Qualifiers::none());
    let beside = function.push_local(types.ptr, Qualifiers::none());
    let sum = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let add = function.reserve_block();
    let release = function.reserve_block();
    let dangling = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, holder, names.at[0], add));
    function.fill_block(add, summed(sum, holder, beside, names.at[1], release));
    function.fill_block(release, free(&callees, holder, names.at[2], dangling));
    function.fill_block(
        dangling,
        after_the_statement(names.at[2], read(value, sum, names.at[3], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // `beside` is a pointer holding nothing, and it is the only operand the
    // filter keeps. The read through `sum` therefore asks about an allocation
    // this check is no longer carrying, and asks it of nobody.
    assert!(found.is_empty(), "{found:?}");
}

/// An addition of two integers carries what both of them hold.
///
/// The half of ADR-0030 that C says nothing about. Every `i + j` reaches that
/// branch; what is under test here is the case it exists for, an allocation in
/// a local that is not a pointer. The C frontend writes that only for a program
/// C forbids, `int i = p;` being a constraint violation under C17 6.5.16.1 p1
/// that #154 is the missing check for, and a hand-built unit writes it freely.
/// Narrowing here instead would empty the set, and what an empty set costs
/// at a dereference is silence.
///
/// `m` holds nothing, so what the fallback keeps is the site in `n`. Freeing
/// `n` and then the sum is a double free of the one allocation there is.
///
/// Mutation: in `built_from`, drop the fallback, so that an operation with no
/// pointer operand follows neither. The sum reaches no site, the free below
/// answers `Reached::Lost` and drops to `Conclusion::Unknown`, and this fails
/// on that field.
#[test]
fn an_addition_of_two_integers_carries_what_both_hold() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let n = function.push_local(types.int, Qualifiers::none());
    let m = function.push_local(types.int, Qualifiers::none());
    let sum = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let add = function.reserve_block();
    let release = function.reserve_block();
    let again = function.reserve_block();
    let exit = function.reserve_block();

    // Straight into an `int`, which is the whole shape under test.
    function.fill_block(allocate, malloc(&callees, n, names.at[0], add));
    function.fill_block(add, summed(sum, n, m, names.at[1], release));
    function.fill_block(release, free(&callees, n, names.at[2], again));
    function.fill_block(
        again,
        after_the_statement(names.at[2], free(&callees, sum, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    // The second is ADR-0036's and not this test's subject: two operands both
    // contributed, so where in the allocation the sum points is not known.
    assert_eq!(found.len(), 2, "{found:?}");
    assert_eq!(found[0].kind, Kind::DoubleFree);
    assert_eq!(found[0].conclusion, Conclusion::Unsafe);
    assert_eq!(found[0].at, names.at[3]);
    assert_eq!(found[0].freed, Some(names.at[2]));
    assert_eq!(found[0].made, Some(names.at[0]));
    assert_eq!(found[1].kind, Kind::InteriorFree);
    assert_eq!(found[1].unproven, Some(Unproven::Offset));
}

/// `to = -of`, where `to` is a local or a place through a pointer.
fn negated(to: Place, of: LocalId, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: to,
            value: Rvalue::Unary {
                op: UnOp::Neg,
                operand: Operand::Copy(Place::local(of)),
            },
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// A unary operator carries what its operand holds, as an addition of two
/// integers does: `int n = malloc(..); int m = -n; free(n); free(m);` frees
/// the one allocation there is twice. No C program reaches it, since `int n
/// = p;` is refused; an integer a call this check cannot read returned is
/// the shape it is for (#806). See `built::built_from`.
///
/// Mutation: give the assignment's `Rvalue::Unary` arm in
/// `Allocations::element` `Held::none`, as it was; `m` reaches no site, the
/// second free answers `Reached::Lost`, and this fails on the kind.
#[test]
fn a_unary_operator_carries_what_its_operand_holds() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let n = function.push_local(types.int, Qualifiers::none());
    let m = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let negate = function.reserve_block();
    let release = function.reserve_block();
    let again = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, n, names.at[0], negate));
    function.fill_block(negate, negated(Place::local(m), n, names.at[1], release));
    function.fill_block(release, free(&callees, n, names.at[2], again));
    function.fill_block(
        again,
        after_the_statement(names.at[2], free(&callees, m, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found[0].kind, Kind::DoubleFree, "{found:?}");
    assert_eq!(found[0].at, names.at[3]);
    assert_eq!(found[0].made, Some(names.at[0]));
}

/// The same through a store, `*pp = -n;` with `pp` the address of `m`: the
/// value a store puts down is built by the same rule as an assignment's.
///
/// Mutation: give the store's `Rvalue::Unary` arm in `Allocations::carried`
/// `Held::none`, as it was; `m` reaches no site, the free is doubted as
/// `Lost(NoSiteKnown)`, and this fails on that.
#[test]
fn a_unary_operator_stored_through_a_pointer_carries_what_its_operand_holds() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let n = function.push_local(types.int, Qualifiers::none());
    let m = function.push_local(types.int, Qualifiers::none());
    let pm = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let take = function.reserve_block();
    let negate = function.reserve_block();
    let release = function.reserve_block();
    let again = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, n, names.at[0], take));
    function.fill_block(take, address_of(pm, m, names.at[4], negate));
    function.fill_block(negate, negated(deref(pm), n, names.at[1], release));
    function.fill_block(release, free(&callees, n, names.at[2], again));
    function.fill_block(
        again,
        after_the_statement(names.at[2], free(&callees, m, names.at[3], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found[0].kind, Kind::DoubleFree, "{found:?}");
    assert_eq!(found[0].at, names.at[3]);
    // `m`'s address is taken, so the free is a doubt either way; what
    // the store decides is whether `m` reaches the site at all.
    assert_ne!(
        found[0].unproven,
        Some(Unproven::Lost(LostReason::NoSiteKnown))
    );
}

/// The address of a dereference names no local a write through it lands in.
///
/// **The one place this question is asked that no C program reaches.** C17
/// 6.5.3.2 p3 makes `&*p` the value of `p`, so `r = &*p; *r = q;` writes into
/// whatever `p` points at and not into `p`. The edge a write through a pointer
/// follows can only name a local, so the local it names here is the wrong one,
/// and a rule that *replaces* what that local held acts on it: `p` would be
/// given `q`'s allocation, `free(p)` would take it, and the read through `q`
/// would be proved a use after free in a program that frees `q` never. A union
/// into the wrong local is a widened may-set and a replacement of it is a
/// certainty, which is why the arm answers for the projection now and did not
/// have to before. See ADR-0028.
///
/// The frontend applies the same clause one layer up and folds `&*p` to a copy
/// of `p`, so this is the shape `docs/c-family.md` asks another frontend be
/// able to build rather than one `safec` produces.
///
/// Mutation: clear `writes_elsewhere` at the `Rvalue::Address` arm of
/// `Allocations::element` whatever the place is, rather than only where it
/// names the local itself. The read through `q` becomes `Conclusion::Unsafe`
/// and this fails on the conclusion.
#[test]
fn the_address_of_a_dereference_is_not_an_edge_to_the_local() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let other = function.push_local(types.ptr, Qualifiers::none());
    let alias = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let allocate_other = function.reserve_block();
    let address = function.reserve_block();
    let store = function.reserve_block();
    let release = function.reserve_block();
    let after = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(
        allocate,
        malloc(&callees, held, names.at[0], allocate_other),
    );
    function.fill_block(
        allocate_other,
        malloc(&callees, other, names.at[1], address),
    );
    // `alias = &*held`, which C makes `held` itself.
    function.fill_block(address, address_of_deref(alias, held, names.at[2], store));
    function.fill_block(store, write(alias, other, names.at[3], release));
    function.fill_block(release, free(&callees, held, names.at[4], after));
    function.fill_block(
        after,
        after_the_statement(names.at[4], read(value, other, names.at[5], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // Whatever else is said, nothing here is proved: `other`'s allocation was
    // never freed, and a program that frees it never must not be told it did.
    assert!(
        found
            .iter()
            .all(|finding| finding.conclusion != Conclusion::Unsafe),
        "{found:?}"
    );
}

/// Nothing, in a block that falls through to `then`.
///
/// So that [`after_the_statement`] has somewhere to put a sequence point that
/// is the only thing in its block, which is what one arm of a branch needs in
/// order to differ from the other in that alone.
fn nothing(then: BlockId) -> Block {
    Block {
        elements: vec![],
        terminator: Terminator::Goto(then),
    }
}

/// A free sequenced on one arm and not on the other is not a proof.
///
/// **The one place the join of two frees is asked this, and no C program
/// reaches it.** The frontend ends every full expression with a sequence
/// point, so a free always meets one before any branch can join two of them,
/// and the two flags always agree by the time they meet. The IR allows them to
/// differ and `docs/c-family.md` asks that another frontend be able to build
/// it, so the rule is answered here rather than left to the arm nobody
/// exercises.
///
/// A path that reached here with the order still open is a path on which this
/// is not a proof, so the conjunction is the only answer that keeps the
/// weaker path's doubt. An invariant on a lattice value has to hold after
/// the join, and a flag that grew on one side would be a
/// proof assembled out of two halves neither of which had one.
///
/// Mutation: make `Freeing::joined` answer `self.sequenced || other.sequenced`.
/// The read becomes a proved use after free and this fails on the conclusion.
#[test]
fn a_free_sequenced_on_one_arm_only_is_not_a_proof() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let decide = function.reserve_block();
    let left = function.reserve_block();
    let sequenced = function.reserve_block();
    let right = function.reserve_block();
    let open = function.reserve_block();
    let join = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], decide));
    function.fill_block(decide, branch(left, right, names.asked));

    // One arm ends the full expression its free is in, the way the frontend
    // does.
    function.fill_block(left, free(&callees, held, names.at[1], sequenced));
    function.fill_block(sequenced, after_the_statement(names.at[1], nothing(join)));

    // The other does not, which is the only difference between them.
    function.fill_block(right, free(&callees, held, names.at[2], open));
    function.fill_block(open, nothing(join));

    function.fill_block(join, read(value, held, names.at[3], exit));
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unknown);
    assert_eq!(
        found[0].unproven,
        Some(Unproven::Unsequenced),
        "the order is what is open"
    );
    // The earlier of the two, which is the rule the span half of the join
    // keeps while the flag half takes the weaker answer.
    assert_eq!(found[0].freed, Some(names.at[1]));
}

/// A call writing straight into a local whose address escaped proves nothing.
///
/// **The one place an escape is applied that no C program reaches.** Taking a
/// local's address makes whatever it is given afterwards unproven, and a local
/// is given something in three places: a copy, pointer arithmetic, and a
/// call's destination. The frontend writes every call that returns something
/// into a fresh temporary and copies it out, so a C program always arrives
/// through the copy; the IR says a call may write anywhere, and
/// `docs/c-family.md` asks that another frontend be able to build this without
/// the C one present.
///
/// The free is what makes the omission visible: a free of an unknown site is
/// reported, and a free of a live one is not, so dropping the rule turns this
/// from one finding into none.
///
/// **Freed through a second local that shares the allocation**, because
/// freeing `held` itself would prove nothing about this rule. `held`'s address
/// escaped, so `Known::reached_by` answers `Reached::Lost` for it however the
/// sites are marked, and the report would stand with the rule deleted. What
/// the rule is about is the allocation rather than the local, and only a
/// holder that did not escape can ask about the allocation alone.
///
/// Mutation: drop `unproved` from the call's destination in the terminator's
/// transfer. The site stays live, the free through `shared` is an ordinary
/// one, nothing is reported at all, and this fails on the length. That
/// direction is the point: what the rule is holding off here is silence, not a
/// wrong answer.
#[test]
fn a_call_into_a_local_whose_address_escaped() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let escape = function.push_local(types.ptr_ptr, Qualifiers::none());
    let shared = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let escaped = function.reserve_block();
    let again = function.reserve_block();
    let share = function.reserve_block();
    let release = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], escaped));
    function.fill_block(escaped, address_of(escape, held, names.at[1], again));
    // Straight into `held`, which is the shape the frontend never builds.
    function.fill_block(again, malloc(&callees, held, names.at[2], share));
    function.fill_block(share, copy(shared, held, names.at[3], release));
    function.fill_block(release, free(&callees, shared, names.at[4], exit));
    function.fill_block(exit, after_the_statement(names.at[4], returns()));

    let found = concluded(unit, &sources, function);

    // One free of one allocation, and it is still not something this check can
    // rule out, because anything holding the address could have put a freed
    // pointer there between the call and here. Without the escape outliving
    // the call, the site is live, the free is ordinary, and nothing is
    // reported at all.
    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::DoubleFree);
    assert_eq!(
        found[0].conclusion,
        Conclusion::Unknown,
        "the escape outlived the call that wrote over it"
    );
    assert_eq!(found[0].at, names.at[4]);
}

/// A call written through a pointer gives the pointer nothing.
///
/// **The neighbouring shape, and the frontend builds this one no more than it
/// builds the one above.** A call's destination is a `Place`, so the IR lets
/// it carry a projection; the lowering writes every call that returns
/// something into a fresh temporary and copies it out, so `*pp = malloc(4);`
/// arrives as a call into a local and a separate assignment through the
/// pointer. What the guard says is
/// that the local a projection starts from is not what the call wrote to, and
/// handing it the allocation would name the pointer as the thing that was
/// allocated.
///
/// The free is what makes the omission visible, and by a different route from
/// the test above. That one's local escaped, so ADR-0017's rule answers for
/// it; this one's local never does, and `Known::reached_by` says nothing about
/// a local reaching no site however it came to reach none. What answers
/// `Reached::Lost` here is `Allocations::touching`'s own rule for an argument
/// that reached nothing at all, which is why deleting that rule fails this
/// test along with the five that are about it.
///
/// Either way the free is reported. Without the guard the pointer holds a live
/// allocation and a first free of one is reported by nobody.
///
/// Mutation: answer `Strong::assigned` for a place of dereferences, the guard
/// above the call's destination in `Allocations::call`. Nothing is reported
/// and this fails on the length, which is the direction that matters: it is
/// the check going quiet.
#[test]
fn a_call_written_through_a_pointer_gives_the_pointer_nothing() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let pointer = function.push_local(types.ptr_ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let release = function.reserve_block();
    let exit = function.reserve_block();

    // Written out rather than built by `malloc`, which writes into a
    // `Place::local`. A second builder taking a projection would have this one
    // caller.
    function.fill_block(
        allocate,
        Block {
            elements: vec![],
            terminator: Terminator::Call {
                callee: safec_ir::ir::Called::Direct(callees.malloc),
                arguments: vec![],
                destination: Some(Place::new(pointer, vec![Projection::Deref])),
                then: Some(release),
                origin: Origin::Written(names.at[0]),
            },
        },
    );
    function.fill_block(release, free(&callees, pointer, names.at[1], exit));
    function.fill_block(exit, after_the_statement(names.at[1], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(
        found[0].unproven,
        Some(Unproven::Lost(LostReason::NoSiteKnown))
    );
}

/// A read of what a site used to name is not a read of what it names now.
///
/// **No C program reaches this and a frontend can build it.** A site is the
/// local a call writes into, and the lowering gives every call that returns
/// something a fresh temporary, so two allocations in one full expression are
/// two sites; here they are one, which is what makes the read above the second
/// call name a site the second call has taken over. Left standing, the free below would be
/// reported against a read of an allocation it has nothing to do with, and the
/// caret would sit on a line that read something else.
///
/// Nothing separates the read from the free, so the reads carried forwards are
/// what this is about: with the rule the entry names a site that is gone and is
/// dropped with it, and the free is an ordinary first free of a live
/// allocation.
///
/// Mutation: leave `Known::pending` alone in `Known::reborn`. The read is still
/// carried, the free meets it, and an unproven use after free is reported that
/// no execution can perform, so the count below is 1 and this fails.
#[test]
fn a_read_of_a_site_handed_to_a_second_allocation_is_not_carried_to_its_free() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let live = function.reserve_block();
    let again = function.reserve_block();
    let release = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], live));
    function.fill_block(live, read(value, held, names.at[1], again));
    // The same local, so the same site: this is where it stops naming the
    // allocation the read above went through.
    function.fill_block(again, malloc(&callees, held, names.at[2], release));
    function.fill_block(release, free(&callees, held, names.at[3], exit));
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert!(found.is_empty(), "{found:?}");
}

/// A read carrying exactly a call's span is not taken for one of its arguments.
///
/// **No C program reaches this and a frontend can build it.** The C lowering
/// gives a call's argument reads spans strictly inside the call's, and a read
/// in another operand a span outside it, so an equal span never arrives from C.
/// Here the read and the free share one, with no marker between them, which is
/// what a frontend that attributed a whole expansion to one span would build.
/// Nothing says the read is behind the free, so it is carried to it and
/// reported, which is the direction ADR-0043 chose for this mistake.
///
/// Mutation: let `memory/report.rs::inside` answer `true` for an equal span, by
/// dropping its `inner != outer`. The read is skipped as if it were an
/// argument, nothing is reported, and this fails.
#[test]
fn a_read_with_the_span_of_a_later_free_is_still_carried_to_it() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let live = function.reserve_block();
    let release = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], live));
    function.fill_block(
        live,
        after_the_statement(names.at[0], read(value, held, names.at[1], release)),
    );
    // The same span as the read above, and nothing between them.
    function.fill_block(release, free(&callees, held, names.at[1], exit));
    function.fill_block(exit, after_the_statement(names.at[1], returns()));

    let found = concluded(unit, &sources, function);

    assert!(
        found
            .iter()
            .any(|finding| finding.kind == Kind::UseAfterFree
                && finding.unproven == Some(Unproven::Unsequenced)),
        "{found:?}"
    );
}

/// A read whose span starts inside a call's and ends past it is not one of the
/// call's arguments.
///
/// **No C program reaches this pending at the call, and a frontend can build
/// it.** An argument ends where its call's parentheses do, so a read reaching
/// past the call is not written inside it. The C lowering does make such
/// spans, since it writes a `?:` arm at the whole conditional's span, so the
/// read in `h(x) ? *a : 0` starts where `h(x)` does; but that read runs after
/// the call and is never pending when it is asked. A `||` operand did the
/// same until #147. Nothing orders the read below before the free, so it is
/// carried to it and reported.
///
/// Mutation: drop `inner.end() <= outer.end()` from `memory/report.rs::inside`.
/// The read counts as inside the free, is skipped, nothing is reported, and
/// this fails. Nothing else in the workspace fails, which is why this exists.
#[test]
fn a_read_reaching_past_a_later_free_is_still_carried_to_it() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let live = function.reserve_block();
    let release = function.reserve_block();
    let exit = function.reserve_block();

    // From where the free starts to two bytes past where it ends.
    let at = names.at[1];
    let reaching = Span::new(at.file(), at.start(), at.end() + 2);

    function.fill_block(allocate, malloc(&callees, held, names.at[0], live));
    function.fill_block(
        live,
        after_the_statement(names.at[0], read(value, held, reaching, release)),
    );
    function.fill_block(release, free(&callees, held, at, exit));
    function.fill_block(exit, after_the_statement(at, returns()));

    let found = concluded(unit, &sources, function);

    assert!(
        found
            .iter()
            .any(|finding| finding.kind == Kind::UseAfterFree
                && finding.unproven == Some(Unproven::Unsequenced)),
        "{found:?}"
    );
}

/// What a call is handed is carried as the sites it held where the call was
/// reached, not the ones the call leaves behind.
///
/// **No C program reaches this and a frontend can build it**, for the reason
/// the test above gives: here the call writes its result into the local it was
/// handed, so the site that local names becomes the call's own allocation and
/// the one `helper` read is gone. Nothing separates the call from the free, so
/// what the call was handed is carried to it. Recorded before the transfer, it
/// names the old allocation and `Known::reborn` drops it with the site; nothing
/// is said about `helper` being handed anything freed, because the free is of
/// what `helper` returned.
///
/// Mutation: record `Read::Argument` after the call's transfer rather than
/// before it in `Allocations::call`. The entry names the new allocation,
/// the free meets it, and an `SC0407` is reported at `helper` about a pointer
/// it was never handed, so this fails.
#[test]
fn what_a_call_was_handed_is_carried_as_it_was_before_the_call() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let handed = function.reserve_block();
    let release = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], handed));
    // `held = helper(held)`, into the local itself, so into the same site.
    function.fill_block(
        handed,
        after_the_statement(
            names.at[0],
            Block {
                elements: vec![],
                terminator: Terminator::Call {
                    callee: safec_ir::ir::Called::Direct(callees.helper),
                    arguments: vec![Operand::Copy(Place::local(held))],
                    destination: Some(Place::local(held)),
                    then: Some(release),
                    origin: Origin::Written(names.at[1]),
                },
            },
        ),
    );
    function.fill_block(release, free(&callees, held, names.at[2], exit));
    function.fill_block(exit, after_the_statement(names.at[2], returns()));

    let found = concluded(unit, &sources, function);

    assert!(
        !found
            .iter()
            .any(|finding| finding.kind == Kind::ArgumentAfterFree),
        "{found:?}"
    );
}

/// A read in a call's own argument, with no marker, is a suspicion this check
/// keeps.
///
/// **A boundary, not a goal.** `free(p + *p)` is a program C defines: C17
/// 6.5.2.2 p10's first sentence puts a sequence point after the arguments and
/// before the call, so the read is ordered before the free and there is
/// nothing to report. This answers `Unknown` about it, because the IR below
/// says nothing about that point.
///
/// ADR-0026 is what the C frontend emits so that it does:
/// `Element::ArgumentsEvaluated`, between the argument operations and the
/// call. `docs/c-family.md` is where the obligation is written down, because
/// the reader who needs it is whoever writes the second frontend, and this is
/// here so the boundary has a name. The direction is the tolerable one, a
/// suspicion rather than a proof, which is the same bias
/// [`after_the_statement`] documents for the other marker.
///
/// Mutation: emit an `Element::ArgumentsEvaluated` before the call, which is
/// what the frontend does. Nothing is reported and this fails, which is the
/// half that says the element is what the answer turns on.
#[test]
fn a_read_in_an_argument_with_no_marker_is_reported_unproven() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let argument = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], argument));

    // The read and the free in one block with nothing between them, which is
    // the shape `free(p + *p)` has: the argument is computed by an element and
    // handed to the call that ends the block.
    let mut evaluated = free(&callees, held, names.at[2], exit);
    evaluated.elements = read(value, held, names.at[1], exit).elements;
    function.fill_block(argument, evaluated);

    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].kind, Kind::UseAfterFree);
    assert_eq!(found[0].conclusion, Conclusion::Unknown);
    assert_eq!(found[0].at, names.at[1], "the read, not the call");
    assert_eq!(
        found[0].unproven,
        Some(Unproven::Unsequenced),
        "and what is open is the order C in fact settled"
    );
}

/// A read carried to a call that allocates is not a question that call answers.
///
/// **The comparison is empty for every conforming C program, and this is the
/// shape where it is not.** A callee is classified by the name it was declared
/// with, and C17 7.22.3.4 gives `malloc` a size, so the reads carried to one
/// are compared against arguments that hold no allocation and the arm that
/// answers for it decides nothing. Here the allocating callee is handed the
/// very local the read above went through.
///
/// **A C program reaches it too**, by declaring `void *malloc(int *n);` and
/// passing a pointer: `int y = g(*p) + k(malloc(p));` is silent where the same
/// program spelling that callee `mm` reports, measured. Such a program has no
/// behaviour C defines, because C17 7.1.3 reserves the name, which is the
/// clause `Callee`'s own doc is about. It is written as IR here so that what
/// the test turns on is the arm rather than that clause.
///
/// It has to stay silent. `malloc` frees nothing, so there is no order for C
/// to have left open and nothing to be unproven about; reporting here would put
/// a use after free on an allocation.
///
/// The destination is a second local, so that nothing here is the site being
/// handed to a new allocation: that rule clears the carried reads for its own
/// reason and would hold this test up while the arm under test did nothing.
///
/// Mutation: answer `Callee::Allocates` the way `Callee::Opaque` is answered in
/// `used_before`. One unproven use after free is reported, at the read rather
/// than at the call, carrying `Unproven::Disagreement` and no `freed` span, and
/// this fails on the count. Measured: with the arm as written, the whole
/// workspace stays green when it is mutated, which is why this test exists.
#[test]
fn a_read_carried_to_an_allocating_call_is_not_reported() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());
    let second = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let handed = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], handed));

    // The read and the call in one block with nothing between them, which is
    // the shape the test above uses for a free: the read waits, and the call
    // that ends the block is the one asked about it.
    function.fill_block(
        handed,
        Block {
            elements: read(value, held, names.at[1], exit).elements,
            terminator: Terminator::Call {
                callee: safec_ir::ir::Called::Direct(callees.malloc),
                arguments: vec![Operand::Copy(Place::local(held))],
                destination: Some(Place::local(second)),
                then: Some(exit),
                origin: Origin::Written(names.at[2]),
            },
        },
    );

    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    assert!(found.is_empty(), "{found:?}");
}

/// A write whose type this check cannot name distrusts every escaped local.
///
/// **The one place ADR-0031's narrowing is asked about a type that is not
/// there, and no C program reaches it.** The rule distrusts the escaped locals
/// declared with the type the write writes, which
/// `TranslationUnit::place_ty` answers for the place being written through. It
/// answers `None` for a `Deref` of something that is not a pointer, which its
/// own doc comment says the lowering does not build and a hand-built unit can,
/// so the arm that decides what to do with no type is reachable only from
/// here.
///
/// Narrowing to nothing is the wrong answer: a write this check cannot even
/// name the type of is a write it cannot narrow, and `held` would keep a proof
/// that write may have destroyed. The cost is a report about a program that is
/// defined, which the reader can see, so this is a false positive
/// rather than a silence; it is guarded here because nothing else can reach
/// the arm and an unreached arm is one a later reader deletes.
///
/// The report is observed through `sharer` rather than through `held`, because
/// ADR-0017 has already taken away the report about an escaped local itself,
/// and a guard whose only observer is a report nobody gives passes whatever
/// the fallback answers.
///
/// Mutation: spell the fallback `written_ty.is_some_and(...)` rather than
/// `written_ty.is_none_or(...)` in the `Projection::Deref` arm of
/// `Allocations::element`. The read through `sharer` becomes
/// `Conclusion::Unsafe` and this fails on the conclusion.
#[test]
fn a_write_whose_type_this_check_cannot_name_distrusts_every_escaped_local() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());
    let sharer = function.push_local(types.ptr, Qualifiers::none());
    let alias = function.push_local(types.ptr_ptr, Qualifiers::none());
    // Declared `int`, so `*bogus` has no type at all. No C program declares a
    // pointer this way; `docs/c-family.md` asks that another frontend be able
    // to build the shape, and this is what it costs when one does.
    let bogus = function.push_local(types.int, Qualifiers::none());
    let value = function.push_local(types.int, Qualifiers::none());

    let allocate = function.reserve_block();
    let share = function.reserve_block();
    let escape = function.reserve_block();
    let store = function.reserve_block();
    let release = function.reserve_block();
    let after = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], share));
    function.fill_block(share, copy(sharer, held, names.at[1], escape));
    function.fill_block(escape, address_of(alias, held, names.at[2], store));
    // `*bogus = alias`, a write of a pointer through a place this check cannot
    // name the type of. It may have landed in `held`.
    function.fill_block(store, write(bogus, alias, names.at[3], release));
    function.fill_block(release, free(&callees, held, names.at[4], after));
    function.fill_block(
        after,
        after_the_statement(names.at[4], read(value, sharer, names.at[5], exit)),
    );
    function.fill_block(exit, returns());

    let found = concluded(unit, &sources, function);

    // Reported, and not proved: the write may have put something else in
    // `held`, so the free need not have taken what `sharer` holds.
    assert!(!found.is_empty(), "{found:?}");
    assert!(
        found
            .iter()
            .all(|finding| finding.conclusion != Conclusion::Unsafe),
        "{found:?}"
    );
}

/// A local given a constant that is not a null pointer constant.
///
/// **Not `0`, and that is the whole of why this builder exists.** The rule
/// under test is that an assignment makes a local forget the sites it held,
/// and the C that used to hold it spelled the assignment `p = 0;`. ADR-0027
/// now exempts a free of a pointer proved null from being reported at all, so
/// that spelling answers nothing whatever the lattice does, and a test written
/// with it passes with the rule deleted. A constant this subset cannot even
/// write without a cast keeps the memory check's answer observable, which is
/// what this file is for.
fn given_a_constant(to: LocalId, value: i128, at: Span, then: BlockId) -> Block {
    Block {
        elements: vec![Element::Assign(Operation {
            place: Place::local(to),
            value: Rvalue::Use(Operand::Constant(value)),
            origin: Origin::Written(at),
        })],
        terminator: Terminator::Goto(then),
    }
}

/// A local given something else forgets the allocation it held, so freeing it
/// again is not a double free.
///
/// `free(p); p = 0; free(p);` in C, which is the commonest hygiene the
/// language has. The corpus holds that program as
/// `a_pointer_set_to_nothing_after_a_free_holds_nothing` and it is silent
/// there for two reasons now, the exemption above and this rule, so it can no
/// longer say which of them is working. This asks the lattice on its own.
///
/// **What forgetting costs is the proof, not the report.** A local that
/// reaches no site is one this check has lost the pointer of, so the second
/// free is still spoken about; what it can no longer say is that anything was
/// freed twice. That distinction is `Reached::Lost` against
/// `SiteState::Freed`, and asserting only that nothing is reported would pass
/// on a check that had gone silent instead.
///
/// Mutation: have the arm of `Allocations::element` that assigns a constant
/// leave the destination's sites alone. The second free reaches a site this
/// check watched being freed, the conclusion is `Unsafe`, and this fails.
#[test]
fn a_local_given_a_constant_forgets_the_site_it_held() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let first = function.reserve_block();
    let given = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, held, names.at[0], first));
    function.fill_block(first, free(&callees, held, names.at[1], given));
    function.fill_block(
        given,
        after_the_statement(names.at[1], given_a_constant(held, 17, names.at[2], second)),
    );
    function.fill_block(second, free(&callees, held, names.at[3], exit));
    function.fill_block(exit, after_the_statement(names.at[3], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unknown);
    assert_eq!(
        found[0].unproven,
        Some(Unproven::Lost(LostReason::NoSiteKnown))
    );
    assert_eq!(found[0].freed, None, "nothing here established a free");
}

/// The same rule about a local that named a set of two allocations.
///
/// The set is what ADR-0020 records a free against, on the local rather than
/// on its members, so forgetting it is a second thing to forget and a rule
/// that clears the members alone leaves it behind. The corpus held this as
/// `a_local_given_nothing_forgets_the_set_it_freed`, which the exemption has
/// since silenced for its own reason.
///
/// Mutation: keep the local's record of the set it freed across the
/// assignment. The second free is answered from a set this check calls freed,
/// the conclusion stops being `Unproven::Lost`, and this fails.
#[test]
fn a_local_given_a_constant_forgets_the_set_it_freed() {
    let (sources, names) = sources();
    let (unit, mut function, types, callees) = a_unit(&names, 0);
    let one = function.push_local(types.ptr, Qualifiers::none());
    let other = function.push_local(types.ptr, Qualifiers::none());
    let held = function.push_local(types.ptr, Qualifiers::none());

    let allocate = function.reserve_block();
    let again = function.reserve_block();
    let asked = function.reserve_block();
    let takes_one = function.reserve_block();
    let takes_other = function.reserve_block();
    let first = function.reserve_block();
    let given = function.reserve_block();
    let second = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(allocate, malloc(&callees, one, names.at[0], again));
    function.fill_block(again, malloc(&callees, other, names.at[1], asked));
    function.fill_block(asked, branch(takes_one, takes_other, names.asked));
    function.fill_block(takes_one, copy(held, one, names.at[2], first));
    function.fill_block(takes_other, copy(held, other, names.at[2], first));
    function.fill_block(first, free(&callees, held, names.at[3], given));
    function.fill_block(
        given,
        after_the_statement(names.at[3], given_a_constant(held, 17, names.at[4], second)),
    );
    function.fill_block(second, free(&callees, held, names.at[5], exit));
    function.fill_block(exit, after_the_statement(names.at[5], returns()));

    let found = concluded(unit, &sources, function);

    assert_eq!(found.len(), 1, "{found:?}");
    assert_eq!(found[0].conclusion, Conclusion::Unknown);
    assert_eq!(
        found[0].unproven,
        Some(Unproven::Lost(LostReason::NoSiteKnown))
    );
}

/// A free between the write into the return place and the return is not asked
/// about.
///
/// **A boundary, not a goal.** ADR-0041 asks a `return` at the write into the
/// return place, about the local being written, so that an escaped local is
/// distrusted there as a dereference distrusts it. For C that write and the
/// return are one point, because the lowering puts only a sequence point
/// between them and nothing that frees; another frontend that frees between the two hands back a freed pointer and
/// this says nothing. `docs/c-family.md` is where that obligation is written
/// down for whoever writes the second frontend.
///
/// The same blocks in the order C writes them are reported, which is what
/// keeps the silence from being a unit this check never read: a function that
/// does not return a pointer, or a write it does not recognise, would be quiet
/// in both.
///
/// Mutation: none from inside this file for the silent half, which holds the
/// absence of a rule. Deleting the call to `returned` in `memory::findings`
/// fails the reported half.
#[test]
fn a_free_after_the_write_into_the_return_place_is_not_asked_about() {
    let run = |free_first: bool| {
        let (sources, names) = sources();
        let (unit, _, types, callees) = a_unit(&names, 0);
        let mut function = Function::new(names.function, types.ptr, []);
        let p = function.push_local(types.ptr, Qualifiers::none());
        let returned = function.return_place();

        let allocate = function.reserve_block();
        let first = function.reserve_block();
        let second = function.reserve_block();
        let exit = function.reserve_block();

        function.fill_block(allocate, malloc(&callees, p, names.at[0], first));
        if free_first {
            function.fill_block(first, free(&callees, p, names.at[1], second));
            function.fill_block(
                second,
                after_the_statement(names.at[1], copy(returned, p, names.at[2], exit)),
            );
        } else {
            function.fill_block(first, copy(returned, p, names.at[2], second));
            function.fill_block(second, free(&callees, p, names.at[1], exit));
        }
        function.fill_block(exit, returns());

        concluded(unit, &sources, function)
    };

    let reported = run(true);
    assert_eq!(reported.len(), 1, "{reported:?}");
    assert_eq!(reported[0].kind, Kind::ReturnAfterFree);
    assert_eq!(reported[0].conclusion, Conclusion::Unsafe);

    let found = run(false);
    assert!(found.is_empty(), "{found:?}");
}

/// A byte read out of a table that holds an allocation names that allocation
/// for nothing: freeing the byte leaves the allocation unproven, and a free of
/// the allocation afterwards is a doubt rather than a proved double free.
///
/// A byte is a load, which ADR-0046 decides and ADR-0045 says proves nothing.
/// Built by hand because `free(c)` of a `char` breaks C17 6.5.2.2 p2, and
/// what this holds is the marker on the byte rather than any frontend.
///
/// Mutation: give a byte read the sites stored where it was read from without
/// marking it `loaded`, in `Allocations::read_through`. The free of the byte
/// marks the allocation freed, the second free is `Unsafe`, and this fails.
///
/// Mutation: drop the byte from that marker altogether. The byte holds
/// nothing, the free of the allocation is not asked about at all, and this
/// fails as well, beside the three corpus cases that go silent.
#[test]
fn a_free_of_a_byte_read_out_of_memory_proves_nothing() {
    let (sources, names) = sources();
    let (mut unit, mut function, types, callees) = a_unit(&names, 0);
    let char_ty = unit.push_type(Ty::CHAR);
    let bytes = unit.push_type(Ty::Pointer(char_ty));
    let table = function.push_local(types.ptr_ptr, Qualifiers::none());
    let held = function.push_local(types.ptr, Qualifiers::none());
    let through = function.push_local(bytes, Qualifiers::none());
    let byte = function.push_local(char_ty, Qualifiers::none());

    let make_table = function.reserve_block();
    let make_held = function.reserve_block();
    let store = function.reserve_block();
    let alias = function.reserve_block();
    let load = function.reserve_block();
    let free_byte = function.reserve_block();
    let free_held = function.reserve_block();
    let exit = function.reserve_block();

    function.fill_block(make_table, malloc(&callees, table, names.at[0], make_held));
    function.fill_block(make_held, malloc(&callees, held, names.at[1], store));
    function.fill_block(store, write(table, held, names.at[2], alias));
    function.fill_block(alias, copy(through, table, names.at[3], load));
    function.fill_block(load, read(byte, through, names.at[4], free_byte));
    function.fill_block(free_byte, free(&callees, byte, names.at[5], free_held));
    function.fill_block(
        free_held,
        after_the_statement(names.at[5], free(&callees, held, names.at[6], exit)),
    );
    function.fill_block(exit, after_the_statement(names.at[6], returns()));

    let found = concluded(unit, &sources, function);

    assert!(
        found
            .iter()
            .all(|found| found.conclusion != Conclusion::Unsafe),
        "{found:?}"
    );
    let second = found
        .iter()
        .find(|found| found.at == names.at[6])
        .expect("the free of the allocation is asked about");
    assert_eq!(second.conclusion, Conclusion::Unknown, "{found:?}");
}

/// A function this unit defines under a library name is read as any call
/// this check cannot read, so what it is handed may have been freed by it,
/// and a free after it is a doubt. Read by name it would be the library's:
/// a copy, or a function returning its first argument, frees nothing and the
/// free after it is clean, and a `free` frees and the free after it is a
/// proved double free.
///
/// **One row of each kind this shape can tell apart**, a copy (`memcpy`), one
/// that returns its first argument (`strcpy`), and one that frees (`free`),
/// since the answer is one decision for every name and a name excused from
/// it would be read by its row again. Not a name the table already reads as
/// a call it cannot read, `memcmp` among them, which answers alike either
/// way, nor an allocator, which makes what this shape would hand it.
///
/// **Built as IR because no C reaches it**: where the memory check runs, the
/// frontend refuses a definition of every name it reads by name (`SC0319`),
/// so this is what holds the check's own answer, for IR no such refusal
/// reached. See ADR-0071 rule 1.
///
/// Mutation: let `Allocations::library` answer by name whether or not the
/// function is defined; this fails for every name. Mutation: excuse `strcpy`
/// or `free` from it; this fails for that name.
#[test]
fn a_function_defined_here_under_a_library_name_is_read_as_any_call() {
    for name in ["memcpy", "strcpy", "free"] {
        let (found, the_free) = defined_under(name);
        let at_the_free: Vec<_> = found
            .iter()
            .filter(|finding| finding.at == the_free)
            .collect();
        assert_eq!(at_the_free.len(), 1, "{name}: {found:?}");
        assert_eq!(at_the_free[0].kind, Kind::DoubleFree, "{name}");
        assert_eq!(at_the_free[0].conclusion, Conclusion::Unknown, "{name}");
    }
}

/// What the check concludes of `p = malloc(); name(p, p); free(p);`, with
/// `name` a function defined in the unit, and where the last free is.
fn defined_under(name: &str) -> (Vec<memory::Finding>, Span) {
    let text = format!("{name} free malloc f a b c\n");
    let mut sources = SourceMap::new();
    let file = sources.add_virtual("d.c", &text);
    let word = |at: &str, from: usize| {
        let start = text[from..].find(at).expect("the word is in the text") + from;
        Span::new(file, start as u32, (start + at.len()) as u32)
    };
    let defined_name = word(name, 0);
    let after = name.len();
    let free_name = word("free", after);
    let malloc_name = word("malloc", after);
    let function_name = word("f", free_name.end() as usize);
    let at = [
        word("a", function_name.end() as usize),
        word("b", function_name.end() as usize),
        word("c", function_name.end() as usize),
    ];

    let mut unit = TranslationUnit::new(
        Target::from_triple("x86_64-pc-windows-msvc").expect("a known triple"),
    );
    let int = unit.push_type(Ty::INT);
    let void = unit.push_type(Ty::Void);
    let ptr = unit.push_type(Ty::Pointer(int));
    let callees = Callees {
        free: unit.push_function(Function::declaration(free_name, void, [ptr])),
        malloc: unit.push_function(Function::declaration(malloc_name, ptr, [])),
        helper: {
            // The function with the library's name and a body of its own.
            let mut defined = Function::new(defined_name, void, vec![ptr, ptr]);
            let only = defined.reserve_block();
            defined.fill_block(only, returns());
            unit.push_function(defined)
        },
    };

    let mut function = Function::new(function_name, int, vec![]);
    let held = function.push_local(ptr, Qualifiers::none());
    let allocate = function.reserve_block();
    let called = function.reserve_block();
    let freed = function.reserve_block();
    let exit = function.reserve_block();
    function.fill_block(allocate, malloc(&callees, held, at[0], called));
    function.fill_block(
        called,
        Block {
            elements: vec![],
            terminator: Terminator::Call {
                callee: safec_ir::ir::Called::Direct(callees.helper),
                arguments: vec![
                    Operand::Copy(Place::local(held)),
                    Operand::Copy(Place::local(held)),
                ],
                destination: None,
                then: Some(freed),
                origin: Origin::Written(at[1]),
            },
        },
    );
    function.fill_block(
        freed,
        after_the_statement(at[1], free(&callees, held, at[2], exit)),
    );
    function.fill_block(exit, after_the_statement(at[2], returns()));

    (concluded(unit, &sources, function), at[2])
}
