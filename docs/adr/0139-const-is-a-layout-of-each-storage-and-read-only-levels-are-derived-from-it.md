---
status: "proposed"
date: 2026-12-03
decision-makers: itsakeyfut
---

# `const` is a layout of each storage, and read-only levels are derived from it

## Context and Problem Statement

The IR's `Ty` carries no qualifier, so `const` reaches the memory check as marks the C lowering places on locals: `mark_read_only`, `mark_const_levels` and `mark_carried_levels`, at 28 sites in `lowering.rs`, read at about 20 places in the memory check. Which union members read a store's bytes, and the levels a static's initializer carries, are computed in the lowering too (#1430 to #1432). The read-only default is writable (ADR-0120, ADR-0123), so every spelling that misses a mark is believed: a `const` typedef'd array (#1414), a kept pointer to a union member (#1433), a struct's address converted to its first member's pointer type (#1435). Each was a fix to the next route, which is the shape the stop rule on fix chains asks to design out.

## Decision Drivers

* A spelling the lowering did not foresee must not be able to drop `const`: the answer should come from what the storage is, not from the expression that reached it.
* Forgetting to supply the fact for a new storage should fail to compile, not go silent.
* The IR's `Ty` is matched at about 530 places and compared for equality where exemptions are decided; making `const char *` and `char *` distinct types there is a large audit whose miss is row 6.
* A second frontend (the Clang adapter, `docs/c-family.md`) has to be able to supply the fact from its own types.

## Considered Options

* **A qualifier layout per storage**: each local and static is made with the `const` levels of the pointer held at each pointer-sized offset, and whether its own bytes are read-only, built by the frontend from its types in one function; the memory check derives a store's receiver levels and a value's levels from the storage and the offset.
* Qualifiers in the IR's `Ty`, per pointer level, with read-only derived inside `safec-ir` from types.
* The marks as they are, each route fixed on its own, and `push_local` taking the levels as a required argument.

## Decision Outcome

Chosen option: "a qualifier layout per storage", by the owner's decisions on #1441's design run.

1. **The layout.** `safec-ir` gains `Qualifiers`: whether the storage's own bytes are read-only, the levels a value of its declared type is read at (an array's as the pointer it decays to, which the pointer at offset 0 does not answer for an array or a struct), and the pointers it holds, each with the levels its own reader keeps. The pointers are a tree shaped like the type: an array is one run of its element however long it is, so the layout grows with the type's shape and not its length. A union lays its members' runs over the same bytes, and the least `const` of a byte's readers (ANDed) and the most (ORed) are asked of the runs that hold a pointer there. A local or a static cannot be made without one: `Qualifiers::none()` is written out where a storage has none, so its absence is a choice someone made, and a new constructor that leaves it out fails to compile.
2. **The frontend builds it from its types in one function**, applying C17 6.7.3 p10 (a qualifier on an array type qualifies its elements) and laying a union's members over the same offsets.
3. **A store's receiver levels** (ADR-0123's reader record per storage) are the least `const` levels the landing storage's layout keeps at the store's offset, not the levels of the lvalue's or the temporary's declared type.
4. **A value's levels** are the most `const` levels the storage it names keeps at its position, joined over every storage it may name; what this check does not follow keeps its `Unknown` rules (ADR-0121, ADR-0123). A cast between pointer types therefore drops nothing.
5. **The marks and the lowering's union readers go** once the layout answers what they answered.

This replaces where ADR-0123's reader record and ADR-0120's mark on values take their levels from; the rules about which doors ask, and what is believed of what arrives, stand.

### Confirmation

Lands with #1441's sub-issues, in order: the carrier first, with every corpus case unchanged by message and caret; then #1414, #1435 and #1433, each with a memory case that goes silent when its level is taken from the expression again; then the removal of the marks, which fails to compile wherever one is still read.

### Consequences

* Good, because a new spelling of a store or an address reaches the same storage and offset, and gets the same answer.
* Good, because a second frontend supplies one layout per storage rather than marks at every temporary.
* Bad, because the layout repeats in the IR a fact the frontend's types already hold, kept in step by the one function that builds it.
* Bad, because a value's levels now follow points-to, so imprecision there over-asks (row 4).
* What would reverse this: the IR's `Ty` carrying qualifiers, which would make the layout derivable rather than supplied.
