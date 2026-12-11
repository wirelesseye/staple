//! The compiler's integration tests, built as one executable.
//!
//! Cargo runs test executables one after another, and each links all of LLVM.
//! One executable links once and keeps every test thread busy until the end.
//! A new test file needs a `mod` line here.

// Tests compile the standard library many times over; mimalloc keeps the
// compiler's small allocations from dominating the suite.
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

mod common;

mod allocation;
mod blanket_companions;
mod bool_alias;
mod char;
mod compiled_engine;
mod compiler;
mod constructor_inference;
mod conversions;
mod debug_size;
mod derive_default;
mod derive_eq;
mod dict;
mod diverging_receivers;
mod effect_rows;
mod hash;
mod integer_operations;
mod io;
mod iterator_operations;
mod large_arrays;
mod lift;
mod lowered_emitter;
mod macro_hygiene;
mod match_patterns;
mod modules;
mod number_literals;
mod prefix_operators;
mod product_packs;
mod rand;
mod recursive_types;
mod resource_dependencies;
mod separate_compilation;
mod string_builder;
mod string_operations;
mod structural_companions;
mod sum_equality;
mod track_caller;
mod type_alias;
mod unique_gc;
mod warnings;
