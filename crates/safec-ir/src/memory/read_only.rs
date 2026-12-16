//! Writes that may reach storage the program may not modify: a static
//! defined `const`, a `const` local, a string literal (C17 6.7.3 p6, 6.4.5
//! p7). Asked at the two places a write is made: a store through a pointer,
//! and a call handed a pointer it may write through. See ADR-0120.

use crate::analysis::Conclusion;
use crate::ir::{
    BinOp, Called, Element, FuncId, Function, Operand, Origin, Place, Rvalue, Shape, Terminator,
    Ty, TyId,
};
use crate::library::Callee;

use super::allocations::Allocations;
use super::index::{LocalIdx, Storage};
use super::known::Known;
use super::store::{Landing, StoreKind, Written};
use super::{Finding, Kind};

impl Allocations<'_> {
    /// Every level at which what `local` holds may point at `const`: what
    /// its value was marked with ([`Function::held_levels`]), and below
    /// the storage it may name, the levels every reader of the pointer that
    /// storage holds at its position keeps. A cast between pointer types changes
    /// no storage, so it drops none of them: `(char **)&sv`, with `sv` a
    /// `struct { const char *s; }`, names `sv`, whose pointer at offset 0
    /// points at `const` (#1435). See ADR-0139.
    ///
    /// **What every reader keeps, not what any one does**: a union's
    /// pointer read as `char *` where another member is `const char *` may
    /// hold a writable buffer, and taken at the `const` reader's levels,
    /// `u.a = buf; g(u.a);` was `SC0417`. A store through the union's own
    /// member is asked at that same least reader (#1432), so what it put
    /// there keeps every reader's levels or was reported where it was
    /// stored. **Not yet a store through a kept pointer to a member**, which
    /// is asked at the pointer's declared levels until #1433 asks it at the
    /// union's: `const char **k = &u.b; *k = lit; g((char **)&u);` is
    /// believed until then. The owner's decision on #1435.
    ///
    /// **Not level 0 of what it names**, which is asked of the storage by
    /// name ([`Known::read_only_of`], [`read_only_locals`]). **A position
    /// not known as one byte asks every pointer the storage holds**, which
    /// over-asks where asking fewer would believe a write. A heap block's
    /// contents keep their own marks (`Cell::may_hold_read_only`), and what
    /// this check does not follow keeps the rules it has.
    ///
    /// Mutation: answer `function.held_levels(local)` alone; the `sv` lines
    /// of `a_value_takes_the_levels_of_the_storage_it_names` go silent.
    /// Mutation: `most_at` for a known byte; its `read_through_a_union`
    /// is reported.
    pub(super) fn value_levels(
        &self,
        function: &Function,
        local: crate::ir::LocalId,
        known: &Known,
    ) -> u32 {
        let held = &known.points_to[local];
        let mut levels = function.held_levels(local);
        // **Only a value that reads what it names as a pointer**: below a
        // `struct S *` is a struct, whose readers' levels no receiver of
        // that type says yet (#1433), so taken there, `use(&sv)` and
        // `other = sv` were `SC0417` for every struct holding a pointer to
        // `const` (#1435 review). Mutation: skip this; the `struct S *`
        // lines of `a_value_takes_the_levels_of_the_storage_it_names` are
        // reported.
        if !self.reads_a_pointer_below(function.local(local)) {
            return levels;
        }
        for named in held.names.ones() {
            let qualifiers = match named {
                super::index::Referent::Local(named) => {
                    match function.qualifiers_at(super::index::Idx::index(named)) {
                        Some(qualifiers) => qualifiers,
                        None => continue,
                    }
                }
                super::index::Referent::Static(slot) => {
                    &self
                        .unit
                        .static_object(self.statics[super::index::Idx::index(slot)])
                        .qualifiers
                }
                super::index::Referent::Heap(_) | super::index::Referent::Unknown(_) => continue,
            };
            let below = match held.position.at {
                super::parts::At::Bytes(at) => qualifiers.least_at(at),
                super::parts::At::Moved
                | super::parts::At::Within { .. }
                | super::parts::At::Unknown => qualifiers.most_anywhere(),
            };
            levels |= below << 1;
        }
        levels
    }

    /// Whether a value of type `ty` reads a pointer one dereference down:
    /// a pointer to a pointer, or to an array of them, as `char **` and
    /// `char *(*)[2]` are.
    fn reads_a_pointer_below(&self, ty: TyId) -> bool {
        let Ty::Pointer(mut pointee) = self.unit.ty(ty) else {
            return false;
        };
        while let Ty::Array { element, .. } = self.unit.ty(pointee) {
            pointee = element;
        }
        matches!(self.unit.ty(pointee), Ty::Pointer(_))
    }

    /// Whether a callee handed `place`, through a parameter read at
    /// `parameter` levels, may store a pointer to `const` where a reader of
    /// the storage `place` points at believes it may write: the parameter
    /// lets `*p` be written and says what it holds points at `const`, and a
    /// reader of those bytes says it does not. `set(&u.b)` with `void
    /// set(const char **pp) { *pp = "abc"; }` and `u` a union whose `a` is a
    /// `char *` stores the literal where `u.a` reads it as writable, and the
    /// store, made through a parameter, names nothing the callee's body can
    /// ask (#1433). Only a union's other reader, or a cast, gets here past
    /// the type check, which holds a pointer argument to its parameter's
    /// type. See ADR-0139.
    ///
    /// **A static, and a local only where its readers disagree**: a cast of
    /// a local's address is a pointer whose contents this function's later
    /// reads ask, and asked here as well, `get_into((const int **)a)` with
    /// `int *a[1]` was reported at the call and again at the write through
    /// `a[0]`. A local union's `&l.b` matches the parameter, so nothing
    /// marks what the call wrote, and `g(l.a)` after `set(&l.b)` was
    /// believed (#1433 review). Mutation: ask no local;
    /// `a_store_is_asked_at_the_readers_of_where_it_lands`'s
    /// `passed_a_local_union` goes silent.
    ///
    /// Mutation: answer `false`;
    /// `a_store_is_asked_at_the_readers_of_where_it_lands`'s `passed` goes
    /// silent.
    pub(super) fn lets_store_more_const(
        &self,
        function: &Function,
        place: &Place,
        parameter: u32,
        known: &Known,
    ) -> bool {
        // `*p` itself `const`, nothing is stored through it.
        if parameter & 1 != 0 || !place.steps().is_empty() {
            return false;
        }
        let claims = parameter >> 1;
        if claims == 0 {
            return false;
        }
        let held = &known.points_to[place.local];
        held.names.ones().any(|named| {
            let (qualifiers, local) = match named {
                super::index::Referent::Static(slot) => (
                    Some(
                        &self
                            .unit
                            .static_object(self.statics[super::index::Idx::index(slot)])
                            .qualifiers,
                    ),
                    false,
                ),
                super::index::Referent::Local(named) => (
                    function.qualifiers_at(super::index::Idx::index(named)),
                    true,
                ),
                super::index::Referent::Heap(_) | super::index::Referent::Unknown(_) => {
                    (None, false)
                }
            };
            let Some(qualifiers) = qualifiers else {
                return false;
            };
            let (least, most) = match held.position.at {
                super::parts::At::Bytes(at) => {
                    (qualifiers.least_reader_at(at), qualifiers.most_at(at))
                }
                super::parts::At::Moved
                | super::parts::At::Within { .. }
                | super::parts::At::Unknown => (
                    qualifiers.least_reader_anywhere(),
                    qualifiers.most_anywhere(),
                ),
            };
            least.is_some_and(|least| claims & !least != 0 && (!local || least != most))
        })
    }

    /// Whether every byte of the storage `named` is a pointer: a pointer,
    /// or an array of them however nested.
    fn pointers_throughout(&self, function: &Function, named: super::index::Referent) -> bool {
        let ty = match named {
            super::index::Referent::Local(local) => {
                function.local_at(super::index::Idx::index(local))
            }
            super::index::Referent::Static(slot) => Some(
                self.unit
                    .static_object(self.statics[super::index::Idx::index(slot)])
                    .ty,
            ),
            super::index::Referent::Heap(_) | super::index::Referent::Unknown(_) => None,
        };
        let Some(mut ty) = ty else {
            return false;
        };
        while let Ty::Array { element, .. } = self.unit.ty(ty) {
            ty = element;
        }
        matches!(self.unit.ty(ty), Ty::Pointer(_))
    }

    /// The levels every reader of where a write lands keeps `const`, from
    /// the layouts of the storages it may land in, ANDed: a union's
    /// readers of those bytes all, whatever pointer the write went through
    /// (#1433). `fallback` for a storage no layout speaks of, a block or
    /// what this check does not follow, and wherever the write is not one
    /// exact dereference through its pointer. See ADR-0139.
    ///
    /// `whole` asks every pointer the storage holds, for a library copy,
    /// which may cover any of them; a store writes the one at its
    /// position.
    ///
    /// Mutation: answer `fallback`; `a_store_is_asked_at_the_readers_of_where_it_lands`'s
    /// `kept` and `passed` go silent.
    fn landing_levels(
        &self,
        function: &Function,
        landing: Option<&Landing>,
        known: &Known,
        whole: bool,
        fallback: u32,
    ) -> u32 {
        let Some(landing) =
            landing.filter(|landing| landing.one_step && !landing.through_unrecorded)
        else {
            return fallback;
        };
        let held = &known.points_to[landing.pointer];
        held.names
            .ones()
            .map(|named| {
                let qualifiers = match named {
                    super::index::Referent::Local(named) => {
                        function.qualifiers_at(super::index::Idx::index(named))
                    }
                    super::index::Referent::Static(slot) => Some(
                        &self
                            .unit
                            .static_object(self.statics[super::index::Idx::index(slot)])
                            .qualifiers,
                    ),
                    super::index::Referent::Heap(_) | super::index::Referent::Unknown(_) => None,
                };
                // **A copy only into storage that is pointers throughout**:
                // one may cover bytes no pointer starts at, whose reader a
                // cast decides, and asked at the pointers' readers alone,
                // `memcpy(&S.raw, &s, 8)` beside a `const char *` member was
                // believed (#1433 review). Mutation: skip this;
                // `copied_into_an_integer_beside_a_const_pointer` goes
                // silent.
                if whole && !self.pointers_throughout(function, named) {
                    return fallback;
                }
                let least = qualifiers.and_then(|qualifiers| match held.position.at {
                    super::parts::At::Bytes(at) if !whole => qualifiers.least_reader_at(at),
                    super::parts::At::Bytes(_)
                    | super::parts::At::Moved
                    | super::parts::At::Within { .. }
                    | super::parts::At::Unknown => qualifiers.least_reader_anywhere(),
                });
                least.unwrap_or(fallback)
            })
            .reduce(|here, there| here & there)
            .unwrap_or(fallback)
    }
}

/// Whether `callee`'s body may store through `parameter` into what it
/// points at, or let the pointer go where something else may: a store
/// through it, the pointer copied, converted, moved by arithmetic, its
/// address taken, or handed to a call. A body not here may do anything.
/// **Only a read through it, or a comparison of it, is no store**, which
/// is what `count(const char **pp) { return pp && *pp; }` does (#1433
/// review).
fn may_store_through(callee: &Function, parameter: crate::ir::LocalId) -> bool {
    if !callee.is_defined() {
        return true;
    }
    let whole = |operand: &Operand| matches!(operand, Operand::Copy(place) if place.local == parameter && place.steps().is_empty());
    callee.blocks().any(|block| {
        let elements = block.elements.iter().any(|element| {
            let Element::Assign(operation) = element else {
                return false;
            };
            operation.place.local == parameter
                || match &operation.value {
                    Rvalue::Use(operand) | Rvalue::Reinterpret(operand) => whole(operand),
                    // An operator on a pointer gives an integer, except
                    // arithmetic, which moves it.
                    Rvalue::Unary { .. } => false,
                    Rvalue::Binary { op, lhs, rhs } => {
                        (whole(lhs) || whole(rhs))
                            && !matches!(
                                op,
                                BinOp::Lt
                                    | BinOp::Gt
                                    | BinOp::Le
                                    | BinOp::Ge
                                    | BinOp::Eq
                                    | BinOp::Ne
                            )
                    }
                    Rvalue::Address(place) | Rvalue::VaArg(place) => place.local == parameter,
                    Rvalue::Static(_) => false,
                }
        });
        let terminator = match &block.terminator {
            Terminator::Call {
                callee, arguments, ..
            } => {
                arguments.iter().any(whole)
                    || matches!(callee, Called::Through(operand) if whole(operand))
            }
            Terminator::Goto(_)
            | Terminator::Branch { .. }
            | Terminator::Return
            | Terminator::Abnormal { .. } => false,
        };
        elements || terminator
    })
}

/// The locals of `function` defined `const`, by their position.
fn read_only_locals(function: &Function) -> Vec<LocalIdx> {
    function
        .locals()
        .filter(|&local| function.read_only(local))
        .map(LocalIdx::of)
        .collect()
}

/// Whether a write landing as `landing` may land in read-only storage: a
/// read-only local it may land in by an edge, or a static the pointer it
/// goes through may name, which the value's mark says (`Held::read_only`).
/// The value written through is the pointer's own one dereference down,
/// and what was read out of memory the levels above it deeper.
fn may_land_read_only(landing: &Landing, read_only: &[LocalIdx], known: &Known) -> bool {
    let marked = known
        .read_only_levels_at(landing.pointer, landing.deep - 1)
        .here();
    marked
        || landing
            .targets
            .iter()
            .any(|target| read_only.contains(target))
}

/// Whether the pointer `operand` holds may name read-only storage: a static
/// its value's mark says it may (`Held::read_only`), or a read-only local it
/// may point at, read as the value is, by name or `depth` dereferences down.
fn names_read_only(operand: &Operand, read_only: &[LocalIdx], known: &Known) -> bool {
    let Operand::Copy(place) = operand else {
        return false;
    };
    match depth_of(place) {
        Some(depth) => names_read_only_at(place.local, depth, read_only, known),
        None => false,
    }
}

/// How many dereferences `place` reads below its local, where it is one this
/// check reads levels of.
fn depth_of(place: &Place) -> Option<usize> {
    match place.shape() {
        Shape::Local => Some(0),
        Shape::Deref(depth) => Some(depth),
        Shape::Indexed => None,
    }
}

/// Record a read-only write, **once per caret**: a store into a `const`
/// object that also leaves holding a literal was asked by
/// [`written_read_only`] and by [`stored_read_only`], and the same `SC0417`
/// in the same words was reported twice (#1177). Every door pushes here.
/// Mutation: push directly in `stored_read_only`;
/// `a_store_both_written_and_leaving_read_only_is_reported_once` fails.
///
/// **The same report, not only the same caret**: the same function, kind
/// and span, and the same local where both name one, so two arguments of
/// one call handed read-only storage stay two reports, and a caret in one
/// function never answers for another. A finding that names no local says
/// the same words as one that does at that caret, and gives way to it.
fn report_once(findings: &mut Vec<Finding>, finding: Finding) {
    let same_caret = |found: &Finding| {
        found.function == finding.function && found.kind == finding.kind && found.at == finding.at
    };
    match finding.local {
        // **Any report at the caret answers for one that names no local**,
        // whose words are the same.
        None if findings.iter().any(same_caret) => {}
        None => findings.push(finding),
        // **One that names a local is dropped only for the same local**, and
        // takes the place of one that named none, so the outcome does not
        // turn on which door ran first: two arguments stay two either way.
        Some(_)
            if findings
                .iter()
                .any(|found| same_caret(found) && found.local == finding.local) => {}
        Some(_) => {
            if let Some(unnamed) = findings
                .iter_mut()
                .find(|found| same_caret(found) && found.local.is_none())
            {
                *unnamed = finding;
            } else {
                findings.push(finding);
            }
        }
    }
}

/// [`names_read_only`] of the value read `depth` dereferences below `local`.
fn names_read_only_at(
    local: crate::ir::LocalId,
    depth: usize,
    read_only: &[LocalIdx],
    known: &Known,
) -> bool {
    if depth == 0 {
        let held = &known.points_to[local];
        return known.read_only_of(held).here()
            || held.locals().any(|local| read_only.contains(&local));
    }
    // **And the locals it may point at, read as the value is**: `set(*pp)`
    // with `*pp` holding a `const` local's address was asked for a static
    // alone. Found by review.
    known.read_only_levels_at(local, depth).here()
        || known
            .levels_below(local, depth)
            .1
            .iter()
            .any(|local| read_only.contains(local))
}

/// Whether what `ty`'s last pointer level points at is `void`: a reader
/// whose type says nothing of what lies below it.
fn ends_in_void(analysis: &Allocations<'_>, ty: TyId) -> bool {
    let mut ty = ty;
    while let Ty::Pointer(pointee) = analysis.unit.ty(ty) {
        ty = pointee;
    }
    matches!(analysis.unit.ty(ty), Ty::Void)
}

/// How many levels of pointer `ty` has: `int **` two.
fn pointer_levels(analysis: &Allocations<'_>, ty: TyId) -> usize {
    let mut levels = 0;
    let mut ty = ty;
    while let Ty::Pointer(pointee) = analysis.unit.ty(ty) {
        levels += 1;
        ty = pointee;
    }
    levels
}

/// Whether a level from `from` down of what `place` holds, leaving for a
/// reader of `receiver` whose `const` levels are `levels`, may name read-only
/// storage where the reader believes it may write: a level not to `const`.
/// `int *c = (int *)&k; set2(&c);` with `set2` taking `int **` hands `k` one
/// level below. See ADR-0121.
///
/// **Past the levels `receiver` has, where `beyond`**, while anything is
/// named there: a reader handed a `void *` or a `char *` may convert it
/// back and write at a level its type never said, and nothing says `const`
/// there. Asked only to the receiver's depth, `void *f(void)` returning a
/// block that holds `(int *)&k` was believed (#1134 review). A library
/// function this check reads by name is not, since what it does with what
/// it is handed is known, and a copy is asked as the store it is
/// ([`copied_read_only`]). Mutation: stop at the receiver's depth;
/// `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
/// `returned_as_void` goes silent.
fn below_read_only(
    analysis: &Allocations<'_>,
    place: &Place,
    (receiver, levels): (TyId, u32),
    (from, beyond): (usize, bool),
    read_only: &[LocalIdx],
    known: &Known,
) -> bool {
    let Some(depth) = depth_of(place) else {
        return false;
    };
    let typed = pointer_levels(analysis, receiver);
    // Only past a pointer: an integer's reader reads no level below it.
    // **Bounded by what is named, not by a declared type**: `void *` slots
    // chain a literal as deep as the program likes, and stopped at the
    // deepest pointer the function declares, `x[0] = y; y[0] = "ab";
    // take(x);` was believed (#1159). A chain of distinct storages is no
    // longer than there are storages, twice the locals, and the walk stops
    // where a level names nothing. See ADR-0123. Mutation: stop at
    // `analysis.deepest_pointer`; `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
    // `chained_through_void_slots` goes silent.
    let last = if beyond && typed > 0 {
        typed.max(2 * analysis.locals + 1)
    } else {
        typed
    };
    // **Or where the value carries a read-only level there**, which names
    // nothing: a `const char ***` parameter's memory holds no name a level
    // down, and stopped there, `take_any(pp)` was believed where main
    // reported it (#1165 review). Mutation: ask only what is named;
    // `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
    // `arrived_three_deep_handed_as_void` goes silent.
    let named_at = |level: usize| {
        level < typed
            || level == 0
            || known.read_only_levels_at(place.local, depth + level) != super::parts::ReadOnly::NONE
            || {
                let (sites, locals) = known.levels_below(place.local, depth + level - 1);
                !sites.is_empty() || !locals.is_empty()
            }
    };
    // A level past `typed` has no bit set, so it is asked as writable. **Of
    // what the value certainly reaches where the reader keeps `const` at its
    // last level**: through a pointer read out of a global, every escaped
    // block stood for the `char` a `const char *` reader reaches, `*out =
    // G;` was reported (#1145). **And of everything it may reach where the
    // reader does not**, a `void *` or a `char *`, which may convert back
    // and write: asked of what it certainly reaches alone, a call's result
    // handed as `void *` lost every block it may return, and a literal kept
    // behind one was believed (#1163 review). See ADR-0122 and ADR-0123.
    // Mutation: ask past `typed` as within it;
    // `a_pointer_read_out_of_a_global_stored_through_a_const_out_parameter_is_not_a_write`'s
    // `stored_beside_a_table_handed_on` is reported. Mutation: ask every
    // reader of what is certain alone;
    // `a_call_result_names_what_it_was_shown_apart_from_what_it_may_return`'s
    // `handed_as_void_beside_a_literal_kept` goes silent.
    // **Not a reader whose `const` is on `void`**: a `const void *` may be
    // converted to `char *const *` and written a level down with no cast,
    // so its `const` keeps nothing past its type, and leaving guesses out
    // there believed `use_c(get())` (#1178). Mutation: answer `false` from
    // `ends_in_void`; `a_call_result_names_what_it_was_shown_apart_from_what_it_may_return`'s
    // `handed_as_const_void_beside_a_literal_kept` goes silent.
    let keeps_const =
        typed > 0 && levels >> (typed - 1) & 1 != 0 && !ends_in_void(analysis, receiver);
    (from..last)
        .take_while(|&level| named_at(level))
        .any(|level| {
            levels
                .checked_shr(u32::try_from(level).unwrap_or(u32::MAX))
                .unwrap_or(0)
                & 1
                == 0
                && if level < typed || !keeps_const {
                    read_only_exactly_at(place.local, depth + level, read_only, known)
                } else {
                    read_only_certainly_at(place.local, depth + level, read_only, known)
                }
        })
}

/// [`read_only_exactly_at`] of what the value read `depth` down certainly
/// reaches, for a level past its reader's type. See ADR-0122.
fn read_only_certainly_at(
    local: crate::ir::LocalId,
    depth: usize,
    read_only: &[LocalIdx],
    known: &Known,
) -> bool {
    known.read_only_levels_named_at(local, depth).here()
        || known
            .levels_named_below(local, depth)
            .1
            .iter()
            .any(|local| read_only.contains(local))
}

/// Whether the value read `depth` dereferences below `local` may name
/// read-only storage, from that level alone: [`names_read_only_at`] reads
/// every level above it as one, which is what a load takes, and asked of a
/// level a reader's type keeps `const` above, `reads(&c)` with `reads`
/// taking `const int **`, it answered for the level the reader may not
/// write. Found while widening the walk for #1134's review.
fn read_only_exactly_at(
    local: crate::ir::LocalId,
    depth: usize,
    read_only: &[LocalIdx],
    known: &Known,
) -> bool {
    // Exact now that each level is read by itself (#1152).
    names_read_only_at(local, depth, read_only, known)
}

/// Report a `return` of a pointer that may name read-only storage from a
/// function whose result is no pointer to `const`: the caller believes it
/// may write through what it is given, as a callee handed one for a
/// non-`const` parameter does, which [`handed_read_only`] asks from the other
/// side. Found by review: `char *get(void) { return "ab"; }` and a write
/// through what `get` returns were believed. Mutation: skip this;
/// `a_write_to_a_string_literal_is_unproven`'s `returned` goes silent.
pub(super) fn returned_read_only(
    findings: &mut Vec<Finding>,
    analysis: &Allocations<'_>,
    function: &Function,
    element: &Element,
    known: &Known,
    func: FuncId,
) {
    let Element::Assign(operation) = element else {
        return;
    };
    if operation.place.local != function.return_place() || !operation.place.steps().is_empty() {
        return;
    }
    let returns_reads_only = function.returns_reads_only();
    let Rvalue::Use(operand) = &operation.value else {
        return;
    };
    let read_only = read_only_locals(function);
    let return_place = function.return_place();
    // **And every level below it its type believes writable**, a block
    // returned holding a pointer to `const` (#1134). Mutation: skip this;
    // `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
    // `returned_block` goes silent.
    let below = match operand {
        Operand::Copy(place) => below_read_only(
            analysis,
            place,
            (
                function.local(return_place),
                function.const_levels(return_place),
            ),
            (1, true),
            &read_only,
            known,
        ),
        // A function's code is not storage a return hands back to write.
        Operand::Constant(_) | Operand::Function(_) => false,
    };
    if below || (!returns_reads_only && names_read_only(operand, &read_only, known)) {
        report_once(
            findings,
            Finding {
                function: func,
                kind: Kind::WritesReadOnly,
                conclusion: Conclusion::Unknown,
                at: operation.origin.span(),
                local: None,
                freed: None,
                made: None,
                unproven: None,
            },
        );
    }
}

/// Report a store through a pointer that may land in read-only storage.
pub(super) fn written_read_only(
    findings: &mut Vec<Finding>,
    analysis: &Allocations<'_>,
    function: &Function,
    element: &Element,
    known: &Known,
    func: FuncId,
) {
    let Some(store) = analysis.store_in(element, known) else {
        return;
    };
    let Some(landing) = &store.landing else {
        return;
    };
    // **A store that initializes is not asked**, as a call that
    // initializes is not ([`handed_read_only`]): only the lowering makes
    // one, into the object it initializes, a braced list's item (#1241).
    // Mutation: ask it; `a_const_local_is_initialized_from_a_braced_list`
    // says `SC0417`.
    if matches!(element, Element::Assign(operation) if matches!(operation.origin, Origin::Initialized(_)))
    {
        return;
    }
    if may_land_read_only(landing, &read_only_locals(function), known) {
        report_once(
            findings,
            Finding {
                function: func,
                kind: Kind::WritesReadOnly,
                conclusion: Conclusion::Unknown,
                at: store.at,
                local: Some(landing.pointer),
                freed: None,
                made: None,
                unproven: None,
            },
        );
    }
}

/// Report a call handed, for a parameter that is no pointer to `const`, a
/// pointer that may name read-only storage: the callee may write through it,
/// whether its body is here or not, and a library writes through its
/// destination. A parameter past the last, where nothing says the callee
/// only reads, is asked as one that may write. **Not `free` or `realloc`**,
/// which release what they are handed rather than write it: a literal
/// freed is the free rules' (`SC0404`), and said as a write it was said
/// wrongly. Mutation: ask them too; `a_string_literal_freed_is_reported`
/// says `SC0417`.
pub(super) fn handed_read_only(
    findings: &mut Vec<Finding>,
    analysis: &Allocations<'_>,
    function: &Function,
    terminator: &Terminator,
    known: &Known,
    func: FuncId,
) {
    let Terminator::Call {
        callee,
        arguments,
        origin,
        ..
    } = terminator
    else {
        return;
    };
    let beyond = match analysis.callee(callee) {
        Callee::Frees | Callee::Reallocates => return,
        Callee::Allocates
        | Callee::ReturnsFirst
        | Callee::Copies
        | Callee::Ends
        | Callee::Reads => false,
        Callee::Opaque => true,
    };
    // **A call through a pointer is read as one through `void unp();`**:
    // its pointee's type carries no `const` levels per parameter, so every
    // argument is asked at its own and none is believed only read. See
    // ADR-0125.
    let called = callee.direct().map(|id| analysis.unit.function(id));
    // **An initializer's call is not asked**: it gives the object the
    // value it starts with, which C17 6.7.3 p6 does not forbid. Only the
    // lowering makes one, a copy or a fill whose destination is the object
    // it is initializing and whose source, where it has one, is a `const
    // void *` it only reads; so no static or literal is written through it
    // (#1244 review, #1241).
    // Mutation: ask it; `a_const_char_array_from_a_string_literal_is_not_a_write`
    // says `SC0417`.
    if matches!(origin, Origin::Initialized(_)) {
        return;
    }
    let read_only = read_only_locals(function);
    let parameters: Vec<_> = called
        .map(|called| called.parameters().collect())
        .unwrap_or_default();
    for (index, argument) in arguments.iter().enumerate() {
        let Operand::Copy(place) = argument else {
            continue;
        };
        // **And every level below it the callee's type believes writable**,
        // `set2(&c)` with `c` holding a pointer to `const` (#1134); past the
        // last parameter, the argument's own type at every level. Mutation:
        // skip this; `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
        // `handed_below` goes silent.
        // **The argument's own `const` levels where no parameter says**, a
        // call through `void unp();`: what it says of itself is what the
        // program wrote, and `unp(&p)` with `p` a `const char *` was asked
        // as writable one level down (#1134 review). Mutation: use `0`;
        // `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
        // `handed_unprototyped` is reported.
        let receiver = match (called, parameters.get(index)) {
            (Some(called), Some(&parameter)) => {
                Some((called.local(parameter), called.const_levels(parameter)))
            }
            (_, None) | (None, Some(_)) => analysis.unit.place_ty(function, place).map(|ty| {
                let depth = depth_of(place).unwrap_or(0);
                let own = function
                    .const_levels(place.local)
                    .checked_shr(u32::try_from(depth).unwrap_or(u32::MAX))
                    .unwrap_or(0);
                (ty, own)
            }),
        };
        let below = receiver.is_some_and(|receiver| {
            below_read_only(analysis, place, receiver, (1, beyond), &read_only, known)
        });
        // **Asked only of a callee that may store through it**: `count(&u.b)`
        // reading `*pp` alone stores nothing (#1433 review). Mutation: ask
        // every callee; `a_store_is_asked_at_the_readers_of_where_it_lands`'s
        // `handed_to_a_counter` is reported.
        let stores_more = match (called, parameters.get(index)) {
            (Some(called), Some(&parameter)) => {
                may_store_through(called, parameter)
                    && analysis.lets_store_more_const(
                        function,
                        place,
                        called.const_levels(parameter),
                        known,
                    )
            }
            (_, None) | (None, Some(_)) => false,
        };
        if below
            || stores_more
            || (!called.is_some_and(|called| called.reads_only_through(index))
                && names_read_only(argument, &read_only, known))
        {
            report_once(
                findings,
                Finding {
                    function: func,
                    kind: Kind::WritesReadOnly,
                    conclusion: Conclusion::Unknown,
                    at: origin.span(),
                    local: Some(place.local),
                    freed: None,
                    made: None,
                    unproven: None,
                },
            );
        }
    }
}

/// At which levels the reader of the storage a store or a copy lands in
/// keeps `const`: every recorded reader's levels where the landing reaches
/// one, a level kept only where all keep it, and `declared`, what the place
/// written through says, for a storage whose reader was not recorded.
/// **One answer for every leaving door**, so that a store and a copy into
/// the same storage cannot read different readers (#1147). See ADR-0123.
///
/// **Only where the landing is placed**: through a pointer read out of a
/// global, every exposed block stood for where it may land, a parameter's
/// memory among them, and that one reader answered for all, so `q = GW; *q
/// = "ab";` was believed beside an unrelated `const char **` parameter
/// (#1165 review). Mutation: ask the records of an unplaced landing too;
/// `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
/// `stored_through_a_global_beside_a_const_parameter` goes silent.
fn reader_levels(known: &Known, landing: Option<&Landing>, declared: u32) -> u32 {
    let Some(landing) = landing else {
        return declared;
    };
    if landing.through_unrecorded || known.points_to[landing.pointer].beyond().any_unknown() {
        return declared;
    }
    landing
        .containers
        .iter()
        .map(|&site| Storage::Heap(site))
        .chain(landing.targets.iter().map(|&local| Storage::Local(local)))
        .map(|place| known.receiver_levels[place].map_or(declared, |levels| levels.mask()))
        .reduce(|here, there| here & there)
        .unwrap_or(declared)
}

/// Report a store, into memory that leaves this function, of a pointer that
/// may name read-only storage at a level the memory's reader believes it may
/// write: `*out = "ab";` through an out-parameter, `G = "ab";` into a static,
/// `*b = (int *)&k;` into a block returned. The reader reads it as the
/// stored-into type, which says nothing of `const` (#1134). The return place
/// is [`returned_read_only`]'s. See ADR-0121. Mutation: skip this;
/// `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
/// `out_parameter` goes silent.
pub(super) fn stored_read_only(
    findings: &mut Vec<Finding>,
    analysis: &Allocations<'_>,
    function: &Function,
    element: &Element,
    known: &Known,
    func: FuncId,
) {
    let Element::Assign(operation) = element else {
        return;
    };
    if operation.place.local == function.return_place() {
        return;
    }
    let Some(store) = analysis.store_in(element, known) else {
        return;
    };
    // Into memory that leaves, as `departed_in_element` reads a departure.
    let leaves = match store.kind {
        StoreKind::Through { .. } | StoreKind::Direct => store.leaves,
        StoreKind::Copy => false,
    };
    if !leaves {
        return;
    }
    let (Rvalue::Use(Operand::Copy(value)), Some(depth), Some(receiver)) = (
        &operation.value,
        depth_of(&operation.place),
        analysis.unit.place_ty(function, &operation.place),
    ) else {
        return;
    };
    // **What the place written through holds**, a cast's operand among it:
    // `*(char **)CG = "ab"` with `CG` a `const char *[2]` lands where every
    // reader keeps `const`, and asked at the cast's type alone was reported
    // (#1165 review). A reader recorded for the memory takes levels away.
    // **Not `Allocations::value_levels`**, the most any reader keeps,
    // which would believe a store into a union's reader that keeps less.
    // **And the readers of where it lands, where a layout says**, whatever
    // pointer it went through (#1433).
    let declared = function
        .held_levels(operation.place.local)
        .checked_shr(u32::try_from(depth).unwrap_or(u32::MAX))
        .unwrap_or(0);
    let declared =
        analysis.landing_levels(function, store.landing.as_ref(), known, false, declared);
    let levels = reader_levels(known, store.landing.as_ref(), declared);
    if below_read_only(
        analysis,
        value,
        (receiver, levels),
        (0, true),
        &read_only_locals(function),
        known,
    ) {
        report_once(
            findings,
            Finding {
                function: func,
                kind: Kind::WritesReadOnly,
                conclusion: Conclusion::Unknown,
                at: operation.origin.span(),
                local: None,
                freed: None,
                made: None,
                unproven: None,
            },
        );
    }
}

/// Report a library copy, into memory that leaves this function, of bytes
/// that may hold a pointer to read-only storage: `memcpy(out, &c, sizeof c)`
/// with `c` a literal is `*out = c;` spelled as a copy, which
/// [`stored_read_only`] asks and this, before #1134's review, did not. The
/// destination's type says nothing of what the bytes are, so every level
/// is asked as writable. See ADR-0121. Mutation: skip this;
/// `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
/// `copied_out` goes silent.
pub(super) fn copied_read_only(
    findings: &mut Vec<Finding>,
    analysis: &Allocations<'_>,
    function: &Function,
    terminator: &Terminator,
    known: &Known,
    func: FuncId,
) {
    let Some(store) = analysis.store_at(terminator, known) else {
        return;
    };
    let Written::Bytes(source) = store.from else {
        return;
    };
    let leaves = match store.kind {
        StoreKind::Copy => store.leaves,
        StoreKind::Through { .. } | StoreKind::Direct => false,
    };
    let Some(receiver) = analysis.unit.place_ty(function, source) else {
        return;
    };
    // **What the destination's reader keeps `const` at**, as a store into it
    // asks: read as `0`, `memcpy(out, &c, 8)` through a `const char **` was
    // `SC0417` where `*out = c;` was not. Where no reader was recorded the
    // bytes say nothing, so every level is asked. See ADR-0123. Mutation:
    // ignore a recorded reader; `copied_into_a_const_out_parameter` reports.
    // **Not what the destination place says**, which a cast to `const`
    // raises: read so, `memcpy((const char **)&G, &s, 8)` into a static was
    // believed (#1176). **This costs a false report** where the destination
    // is declared `const` and no reader was recorded, `memcpy(&CG, &s, 8)`
    // with `CG` a `const char *`, as main before #1165 had it: the IR does
    // not tell a `const` the program declared from one a cast raised, and a
    // copy believed wrongly is the worse failure. Shifted up one, since the source is asked from its
    // level `1`, which is what the destination's reader reads at its level
    // `0`. Mutation: fall back to the destination's `held_levels`;
    // `read_only_storage_below_what_leaves_or_arrives_is_unproven`'s
    // `copied_into_a_static_through_a_const_cast` goes silent.
    // **Where a layout says what every reader of the destination keeps**,
    // that: `memcpy(&CG, &s, 8)` with `CG` a `const char *` lands where
    // every reader keeps `const`, and was the false report above (#1446).
    let declared = analysis.landing_levels(function, store.landing.as_ref(), known, true, 0);
    let levels = reader_levels(known, store.landing.as_ref(), declared)
        .checked_shl(1)
        .unwrap_or(0);
    if leaves
        && below_read_only(
            analysis,
            source,
            (receiver, levels),
            (1, true),
            &read_only_locals(function),
            known,
        )
    {
        report_once(
            findings,
            Finding {
                function: func,
                kind: Kind::WritesReadOnly,
                conclusion: Conclusion::Unknown,
                at: store.at,
                local: None,
                freed: None,
                made: None,
                unproven: None,
            },
        );
    }
}
