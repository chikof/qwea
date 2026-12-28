# Rust style

Source: [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html), plus the public [Rust Style Guide](https://doc.rust-lang.org/nightly/style-guide/) and [API Guidelines](https://rust-lang.github.io/api-guidelines/). Where they conflict, this file wins, then Google, then the public guides.

Dropped from Google's guide because they bind Google build systems, not us: `[chrome]` (small crates, flat `rust_library` layout, `chromium::import!`, no `async`, sequences instead of threads), `[Fuchsia]` (`fuchsia_sync::Mutex`, `#[fuchsia::test]`), Android, gtest. Use plain Cargo layout, `#[test]` and the async runtime the project picks.

Rules marked **[tool]** fail CI. Rules marked **[review]** have no usable lint: the reviewer enforces them.

## Library vs application code

- **Library code** (used by other projects or teams, solves a general problem): API-design rules below are binding.
- **Application code** (one binary, a specific problem): they are strong recommendations. Prefer simple and direct; no premature generalization.

## Setup

Copy `rustfmt.toml` (already in the repo) and paste the lint table below into the root `Cargo.toml`. In a workspace use `[workspace.lints]` and `[lints] workspace = true` in each member.

```toml
[lints.rust]
unsafe_code = "deny"            # allow per module only with a SAFETY comment and review
missing_docs = "warn"           # public items are documented
unreachable_pub = "warn"        # pub only where the API really exposes it

[lints.clippy]
# imports
wildcard_imports = "warn"
enum_glob_use = "warn"
# ownership and signatures
borrowed_box = "warn"
ptr_arg = "warn"
fn_params_excessive_bools = "warn"
struct_excessive_bools = "warn"
# traits
should_implement_trait = "warn"
new_without_default = "warn"
wrong_self_convention = "warn"
len_without_is_empty = "warn"
# errors and panics
unwrap_used = "warn"
unnecessary_unwrap = "warn"
missing_panics_doc = "warn"
missing_errors_doc = "warn"
undocumented_unsafe_blocks = "warn"
# API surface
exhaustive_enums = "warn"
exhaustive_structs = "warn"
must_use_candidate = "warn"
# style
needless_for_each = "warn"
# memory layout (`large_enum_variant` is already on by default in clippy::perf)
rc_buffer = "warn"
trivially_copy_pass_by_ref = "warn"
large_types_passed_by_value = "warn"
inefficient_to_string = "warn"
large_stack_arrays = "warn"
```

`exhaustive_enums` and `exhaustive_structs` fire on every public type. In an application crate `allow` them (the rule only matters across team boundaries); in a library keep them and `allow` per type with a reason.

Checks (`check` in `devenv.nix` runs them):

```sh
cargo fmt --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test --all-features
cargo doc --no-deps   # RUSTDOCFLAGS="-D warnings"
```

## Code organization

- **[review]** Name a file and leaf module after its primary item: `Foo` lives in `foo.rs` (`mod foo`). Modules with no main item may be named freely.
- **[review]** Non-leaf modules hold only `mod` declarations and re-exports. No API implementation there (a little "ties things together" glue is fine). `mod test` counts as a leaf.
- **[review]** Prefer small crates where a unit has one abstraction and few dependencies. A crate that needs subdirectories to stay readable is probably too big.
- **[tool]** No glob imports (`wildcard_imports`, `enum_glob_use`). Allowed: `use super::*` in an inline test module, `use Enum::*` inside a function that is mostly about that enum, `pub use sub::*` in a non-leaf module. No preludes of our own. Reason: globs hide where a name comes from and make bulk refactors harder.
- **[review]** One module per `use`: `use foo::Foo;` and `use foo::bar::{Bar, Baz};`, never `use foo::{Foo, bar::Bar};`. (`imports_granularity = "Module"` in `rustfmt.toml` automates it on nightly.)
- **[review]** Import traits inside the function that needs them, unless the file uses them throughout.
- **[review]** Call free functions through their module: `mem::swap(..)`, not `swap(..)`. Exception: names that are already unambiguous (FFI, single-purpose first-party crates).
- **[review]** Import types and use them bare (`Regex`, not `regex::Regex`). Exceptions: colliding names (`io::Error`, or rename `as IoError`), big type groups, macros and generated code.

## Formatting

- **[tool]** `cargo fmt`: 100 columns, lowercase hex literals (`0xab`), escapes for invisible characters (`\u{200D}`).
- **[review]** `#[rustfmt::skip]` only for deliberate manual alignment (tables, matrices) or generated code. Never for taste.

## Ownership and borrowing

- **[review]** Prefer unique ownership and borrows over `Rc`/`Arc`. Use them when the borrow structure would be unreasonably complex; say why in review.
- **[review]** `.clone()` for genuine deep copies, not to dodge the borrow checker. Cloning an `Rc`/`Arc` is fine.

## Function inputs and outputs

- **[tool]** Take `&T` not `&Box<T>`, `&[T]` not `&Vec<T>`, `&str` not `&String`, `Option<&T>` not `&Option<T>` (`borrowed_box`, `ptr_arg`).
- **[review]** Library code: return iterators (`impl Iterator`) instead of `Vec` and accept `impl IntoIterator` when only iterating. Application code: `Vec` or slice is fine when simpler. Return a `Vec` when callers will own it, index it, or the function builds a new collection.
- **[review]** `impl Into<T>` parameters only in libraries where call-site ergonomics matter. Application code almost never.
- **[tool]** Replace unclear `bool` parameters with an `enum` (`fn_params_excessive_bools` catches the worst). If you keep a `bool`, comment it at the call site: `f(/* verbose= */ true)`.
- **[review]** Choose the error channel by contract:
  - `Option`: failure cause is obvious (`checked_add`).
  - `Result`: recoverable failure the caller must distinguish, usually I/O or external input.
  - `panic!`: a bug or violated invariant the caller could have avoided. Fix the caller; do not handle at runtime. Projects that forbid panics report broken invariants through `Result` instead.
  - Dev-facing binaries may panic on non-fatal errors; tests may panic through assertions.

## Types

- **[review]** Newtype instead of a type alias when the type has distinct semantics, its own API, may change its inner type, or is easy to mix up (`Day`, `Month`, `Year`).
- **[review]** Named fields over tuples and multi-field tuple structs. Single-field newtypes and very local tuples are fine.

## Memory layout

- **[review]** Use niches: `Option<NonZeroU64>` (8 bytes) over `Option<u64>` (16) when 0 is invalid; `Option<&T>`, `Option<Box<T>>` and `Option<Arc<T>>` cost no tag.
- **[review]** `#[repr(C)]` and `#[repr(u8)]` on a dataful enum disable niche filling; padding is never a niche.
- **[review]** `Box<str>`, `Box<[T]>` and `Arc<str>` over `String`, `Vec<T>` and `Arc<String>` for values that never grow (`rc_buffer` only catches `Arc<String>`/`Arc<Vec<T>>`).
- **[tool]** Box big enum variants and pass small `Copy` types by value, large ones by reference (`large_enum_variant`, `trivially_copy_pass_by_ref`, `large_types_passed_by_value`, `large_stack_arrays`).
- **[tool]** No `to_string()` on `&&str`, `&&String` or `&&Cow` (`inefficient_to_string`).
- **[review]** Pin hot types with `const _: () = assert!(size_of::<T>() == N);` right below the type, gated `#[cfg(target_pointer_width = "64")]`; do not hand-order fields on `repr(Rust)`.

## Traits

- **[review]** Library code adds trait impls proactively; application code adds them when needed.
- **[tool]** Implement std traits instead of look-alike methods: `impl FromStr`, not `fn from_str` (`should_implement_trait`).
- **[review]** Use `#[derive]` when it can express the impl.
- **[review]** Libraries take generics (`T: Trait`, `impl Trait`) over `dyn Trait`, unless code size matters or the trait is not dyn-compatible.
- **[review]** Define a trait only to enable generics, to accept/return `impl`/`dyn Trait`, or as an extension trait. Never to organise code; use an inherent `impl`.
- **[review]** Extension traits (adding methods to a foreign type) end in `Ext` (`ForeignTypeExt`) and are owned by whoever owns the type.
- **[review]** Error types: `Copy` when possible. Plain types: `Clone` unless they wrap an external resource, `Default` when there is a default state (`new_without_default`), `PartialEq` over `Eq` and `PartialOrd` over `Ord` unless you need the stronger guarantee, `Hash` + `Eq` (+ `Ord`) if it may be a map key. Types with public fields: derive what all fields derive.
- **[review]** An important `From` impl gets a named constructor too (`new`, `from_foo`).
- **[review]** "Bag of options" structs with public fields implement `Default` so callers write `Opts { a: 1, ..Default::default() }`.

## Concurrency

- **[review]** Never recover data from a poisoned mutex.
- **[review]** Threads and async: use what the project's runtime provides; do not mix runtimes.

## Macros

Prefer in order: plain functions/types/traits, `macro_rules!`, other code generation, proc macros. Macros hurt IDEs and refactoring tools and create dialects. **[review]**

## Naming

- **[tool]** Method conversions: `as_*` (cheap borrow), `to_*` (costly, borrows self), `into_*` (consumes self) (`wrong_self_convention`).
- **[review]** Getters and setters: `foo()` returns `&T` (or `T` if `Copy`), `foo_mut()` returns `&mut T`, `take_foo()` clears and returns the old value, `set_foo(T)`, `replace_foo(T)` returns the old value, `with_foo(|foo| ..)` for closure access (use it for `Mutex`/`RefCell` contents instead of leaking the guard).
- **[review]** Lifetimes: descriptive names for type lifetimes (`'input`). `'_` and one-letter names are fine for simple input/output links (at most two).
- **[review]** Generics: short names tied to the role (`T`, `U` only for unbound contexts like `Vec<T>`; otherwise `K`, `V`, `R`, `Item`...).
- **[review]** Constructors: `new()`, `new_with_foo()`, fallible `try_new()`; value conversions `from_foo()` with a matching `From` impl.
- **[review]** No abbreviations an outsider would not know; never abbreviate by deleting letters inside a word. Wikipedia-level ones (`IpAddr`) are fine.

## Documentation

- **[tool]** Document every public item (`missing_docs`). Omit docs that only repeat the name; allow the lint locally there. Enum variants with self-explanatory names need none.
- **[tool]** Document `# Panics`, `# Errors` (`missing_panics_doc`, `missing_errors_doc`) and `# Safety` for unsafe functions and traits.
- **[review]** `///` for items, `//!` for the module or crate (top of file), `//` for implementation notes and TODOs. Markdown, capitalised, punctuated. Include examples somewhere that show how the crate is used. Mix doc and plain comments freely.

## Other features

- **[tool]** No `unsafe` unless there is no safe way (`unsafe_code = "deny"`). When needed: wrap it in a safe abstraction, isolate it (ideally its own small crate), put a `// SAFETY:` comment on each block (`undocumented_unsafe_blocks`), and justify why safe code cannot do it (benchmarks if for speed).
- **[tool]** Stable Rust only. Unstable features need an issue with the reason and a path to stabilisation.
- **[tool]** If you write `len()`, write `is_empty()` (`len_without_is_empty`).
- **[review]** Do not use `#[doc(hidden)]` items you do not own.
- **[review]** Public `const fn` only if it will stay `const` (removing it is a breaking change).
- **[review]** Operator overloads only for their mathematical/logical meaning.
- **[tool]** Public enums and structs with public fields that other teams use are `#[non_exhaustive]` (`exhaustive_enums`, `exhaustive_structs`). Skip for closed sets (`Color`), two-state enums, or when you commit to fixing breakage yourself. Struct exception: you want callers to use `..Default::default()`.
- **[tool]** `#[must_use]` on functions whose result must be used (pure functions, critical return values; `Result` already is) and on error or lazy-computation types (`must_use_candidate`).
- **[review]** Never run code before `main()` (the `ctor` crate and similar).

## Implementation

- **[review]** Add explicit types when the inferred one is not obvious: `.into()`, `.parse()`, long iterator chains. Prefer `let x: Vec<_> = ..` over turbofish; `_` inside a forced turbofish is fine.
- **[tool]** Pattern-match instead of check-then-unwrap (`unnecessary_unwrap`): `if let Some(v) = opt`, not `if opt.is_some() { opt.unwrap() }`.
- **[tool]** No bare `unwrap()` (`unwrap_used`). When a panic is justified by an invariant the types cannot express, use `expect("why it cannot fail")`. Tests may `allow` it.
- **[review]** `match` on a `#[non_exhaustive]` enum lists the variants you care about and a `_` arm for the rest; if you care about one variant use `if let` / `let ... else`.
- **[review]** Give `assert!` a message when the reason is not obvious, when logging a value helps (`"refund must be positive, got {refund:?}"`), or to separate API misuse from an internal bug. Never repeat the condition in words.
- **[tool]** No `Iterator::for_each` (`needless_for_each`); use `for`. **[review]** Keep combinator chains short; no chain in a `for` header (assign it to a named variable first); switch to a loop when the chain mutates outside state or branches.
- **[review]** No `panic::catch_unwind` in first-party code, except as defence in depth at a critical entry point when the build uses `panic=unwind` and nothing relies on it.
- **[review]** Build strings with `format!`/`write!`, not `a + b + c` (more than two parts) or `str::replace` templating.

## Tests

Plain `#[test]` and `cargo test`. Unit tests in a `mod test` leaf in the same file; integration tests in `tests/`.
