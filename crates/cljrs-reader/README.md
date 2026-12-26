# cljrs-reader

Lexer (tokenizer) and recursive-descent parser for the clojurust language.
Turns raw source text into a `Form` AST that the evaluator and compiler consume.

**Phase:** 2 — lexer and parser fully implemented.

---

## File layout

```
src/
  lib.rs      — module declarations and re-exports
  chars.rs    — char classification predicates (bottom stratum)
  token.rs    — Token enum: one variant per Clojure lexical form
  lexer.rs    — Lexer struct: byte-oriented, UTF-8-safe tokenizer
  form.rs     — Form struct + FormKind enum: the reader AST
  parser.rs   — Parser struct: recursive-descent parser + Iterator impl
  namespaced_map.rs - MapNs prefix validation + pure key qualification for
                      #:ns{…} / #::{…} / #::alias{…} literals
```

---

## Public API

### `token::Token`

Every distinct lexical form the reader can produce:

| Variant | Clojure source | Notes |
|---------|---------------|-------|
| `Nil` | `nil` | |
| `Bool(bool)` | `true` / `false` | |
| `Int(i64)` | `42`, `-7`, `16rFF`, `2r1010` | decimal or radix literal that fits `i64` |
| `BigInt(String)` | `42N`, overflowing radix | decimal digits; sign included when negative |
| `Float(f64)` | `3.14`, `1e10`, `1.5e-3` | |
| `BigDecimal(String)` | `3.14M` | raw text without trailing `M` |
| `Ratio(String)` | `3/4`, `-1/2` | full text including `/` |
| `Char(char)` | `\a`, `\Ɣ`, `\newline`, `\u0041`, `\o33` | any single code point; named chars, `\uXXXX` and `\oNNN` (max `\o377`) resolved |
| `Str(String)` | `"hello\n"`, `"\033"`, `"\uD83D\uDE00"` | escape sequences fully processed: 1–3 digit octal escapes (max `\377`, bounds as in Clojure's `LispReader`); a UTF-16 surrogate pair becomes one scalar value and a lone surrogate is an error |
| `Symbol(String)` | `foo`, `ns/name`, `/`, `..`, `x#` | trailing `#` (auto-gensym) is part of the symbol |
| `Keyword(String)` | `:foo`, `:ns/name` | leading `:` stripped |
| `AutoKeyword(String)` | `::foo`, `::ns/alias` | leading `::` stripped |
| `LParen` / `RParen` | `(` / `)` | |
| `LBracket` / `RBracket` | `[` / `]` | |
| `LBrace` / `RBrace` | `{` / `}` | |
| `Quote` | `'` | |
| `SyntaxQuote` | `` ` `` | |
| `Unquote` | `~` | |
| `UnquoteSplice` | `~@` | |
| `Deref` | `@` | |
| `Meta` | `^`, `#^` | `#^` is the legacy spelling |
| `HashFn` | `#(` | |
| `HashSet` | `#{` | |
| `HashVar` | `#'` | |
| `HashDiscard` | `#_` | |
| `Regex(String)` | `#"[a-z]+"` | raw pattern; no escape processing |
| `ReaderCond` | `#?` | |
| `ReaderCondSplice` | `#?@` | |
| `Symbolic(String)` | `##Inf`, `##NaN` | stores suffix after `##` |
| `TaggedLiteral(String)` | `#inst`, `#uuid` | stores tag name without `#` |
| `NamespacedMap(MapNs)` | `#:ns{`, `#::{`, `#::alias{` | prefix only; the `{` lexes as `LBrace`. The prefix is validated as an unqualified symbol and whitespace before the `{` is skipped |
| `Eof` | — | end-of-file sentinel |

### `lexer::Lexer`

A byte-oriented, UTF-8-safe tokenizer. Tracks byte position, 1-based line, and
1-based byte column so every token carries a precise `Span`.

```rust
pub struct Lexer { /* private */ }

impl Lexer {
    /// Create a new lexer for `source` text from `file` (path or `"<repl>"`).
    pub fn new(source: String, file: String) -> Self

    /// Return the next `(Token, Span)` pair.
    /// Returns `Ok((Token::Eof, _))` at end of input.
    /// Returns `Err(CljxError::ReadError { … })` on invalid input.
    pub fn next_token(&mut self) -> CljxResult<(Token, Span)>

    pub fn source(&self) -> &Arc<String>
    pub fn file(&self) -> &Arc<String>
}

impl Iterator for Lexer {
    type Item = CljxResult<(Token, Span)>;
    // Yields None when next_token returns Token::Eof.
}
```

#### Whitespace and comment handling

- ASCII spaces, tabs, carriage returns, newlines, and commas are skipped.
- `;` through end-of-line is a line comment.
- `#!` at the very start of the file (byte offset 0) is a shebang; the rest of
  that line is skipped.

#### Number parsing rules

- `+`/`-` are only routed to the number path when immediately followed by an
  ASCII digit; otherwise they lex as symbols.
- `3/foo` lexes as `Int(3)` then `Symbol("/foo")`, not a ratio — the `/` is only
  consumed as part of a ratio when the character immediately after it is a digit.
- Radix literals: `NNrDIGITS` where `NN` is 2–36. Overflow of `i64` yields
  `BigInt`.

#### `#` mid-symbol (auto-gensym)

`#` is a *non-terminating* macro character: a leading `#` always triggers
`#`-dispatch (`#(`, `#{`, `#'`, …), but a `#` encountered while a symbol or
keyword token is already in progress is just appended to that token instead
of ending it. This is what makes `x#` lex as the single symbol `Symbol("x#")`
rather than `Symbol("x")` followed by a stray dispatch token — required for
auto-gensym symbols inside syntax-quote (`` `(let [x# 1] x#) ``), which
`cljrs_runtime::interp::syntax_quote` resolves to a unique `x__N__auto__` symbol per
syntax-quote form.

---

### `form::ExpansionCache` / `form::CachedExpansion`

Per-call-site memo of a macro expansion, owned by the call's `Form`, so the
tree-walker expands a call site inside a fn body or `loop` once instead of on
every evaluation (Clojure expands once, at compile time). An entry is valid
only for the macro (`macro_id`, its first arity's process-unique id) and
namespace that produced it. Clones of a list form share one slot (allocated
lazily), so a `(fn ...)` body copied into many closures expands once in total;
a freshly parsed form starts empty.

The same source-site slot also prepares immutable function bodies once.
`function_bodies` stores only syntax (including pre/post desugaring), never
captured values, namespace-dependent parameter resolution, or arity ids.
The owning function site must not be part of the cached bodies, to avoid an
Arc cycle. Clearing the macro entry does not clear the immutable bodies.
`claim_function_body_charge` returns `true` exactly once per slot, so the
first closure built from the shared bodies is charged for them in the GC and
later instances are not.

```rust
pub struct CachedExpansion { pub macro_id: u64, pub ns: Arc<str>, pub form: Arc<Form> }

impl ExpansionCache {
    pub fn get(&self, macro_id: u64, ns: &str) -> Option<Arc<Form>>
    pub fn store(&self, macro_id: u64, ns: Arc<str>, form: Form) -> Arc<Form>
    pub fn clear(&self)
    pub fn function_bodies(&self, prepare: impl FnOnce() -> Vec<Arc<[Form]>>) -> Arc<[Arc<[Form]>]>
    pub fn claim_function_body_charge(&self) -> bool
}
```

---

### `form::Form` / `form::FormKind`

The reader AST. Every `Form` carries a `Span` for diagnostics.

`PartialEq` on `Form` ignores spans and the expansion cache — equality tests
compare only `FormKind`.

```rust
#[derive(Debug)] // Clone is hand-written: a list's clones share `expansion`
pub struct Form {
    pub kind: FormKind,
    pub span: Span,
    /// Memoized macro expansion when this form is a macro call site.
    pub expansion: ExpansionCache,
}

impl Form {
    pub fn new(kind: FormKind, span: Span) -> Self

    /// Total heap bytes owned by this form tree, excluding the Form struct itself.
    /// Used by GcSize implementations to accurately track memory pressure.
    pub fn heap_size(&self) -> usize

    // ── Metadata ──
    /// This form with every `^meta` wrapper removed (stacked metadata included).
    pub fn unmeta(&self) -> &Form
    /// The `^meta` forms attached here, outermost first, plus the annotated form.
    pub fn peel_meta(&self) -> (Vec<&Form>, &Form)
    /// True when the value this form denotes *as data* (inside `quote`) can
    /// carry metadata: collections, symbols, and the reader macros, which
    /// denote lists. Mirrors `supports_meta` in `cljrs-runtime`.
    pub fn quoted_value_supports_meta(&self) -> bool
    /// True when an evaluated-position `^meta` annotation on this form becomes
    /// runtime metadata on the value it produces — a collection literal (the
    /// empty list `()` included; it has no head, so it is not a call) or a
    /// function. Every other form takes the annotation as a compile-time hint,
    /// so `(meta ^{:a 1} (list 1))` is `nil`. Consulted by every execution
    /// tier (`interp::eval` and `lower::anf`), which is what keeps `meta` from
    /// depending on how hot the code got. Does not apply inside `quote`, where
    /// the annotation is data.
    pub fn takes_runtime_meta(&self) -> bool
    /// True for a list headed by `fn` or `fn*`.
    pub fn is_fn_form(&self) -> bool
    /// True when this form, as a `^meta` annotation or `defn` attr-map,
    /// requests `:async` (`^:async`, or a map with a non-`false`/`nil`
    /// `:async`). Shared by the tree-walker and IR lowering.
    pub fn requests_async(&self) -> bool
    /// True for an anonymous fn asking to be async, in any spelling:
    /// `^:async (fn …)`, or one `fn_args_request_async` accepts. IR lowering
    /// refuses a body containing one (a lowered closure cannot be dispatched
    /// as async), so the tree-walker builds it in every tier.
    pub fn is_async_fn_form(&self) -> bool
    /// True when an `fn`'s arguments (after the head) request `:async`:
    /// `(fn ^:async […] …)`, `(fn ^:async name […] …)`, or
    /// `(fn name ^:async […] …)`. Shared by `eval_fn`, IR lowering's `fn`
    /// guard and `defn` lowering.
    pub fn fn_args_request_async(args: &[Form]) -> bool

    // ── Structural views ──
    // Each reports the shape of `unmeta()`, so `^m form` has the same shape as
    // `form`. Special-form parsers ask these instead of matching `FormKind`
    // directly, which is what keeps a `^hint` from changing how a form parses.
    pub fn as_symbol(&self) -> Option<&str>
    pub fn as_keyword(&self) -> Option<&str>
    pub fn as_string(&self) -> Option<&str>
    pub fn as_list(&self) -> Option<&[Form]>
    pub fn as_vector(&self) -> Option<&[Form]>
    pub fn as_map(&self) -> Option<&[Form]>

    // ── Destructuring shape ──
    /// True when this form, used as a variadic `&` rest pattern, selects
    /// Clojure's keyword-argument convention — i.e. it is map-shaped, so the
    /// trailing arguments are normalized into a map before the pattern is
    /// applied rather than destructured as a seq. Shared by the tree-walker
    /// and both lowerers so the tiers cannot disagree (issue #368).
    pub fn is_kwargs_rest_pattern(&self) -> bool
}

impl FormKind {
    /// Heap bytes owned by this node and its children (recursive).
    pub fn heap_size(&self) -> usize
}

#[derive(Debug, Clone, PartialEq)]
pub enum FormKind {
    // Atoms
    Nil,
    Bool(bool),
    Int(i64),
    BigInt(String),
    Float(f64),
    BigDecimal(String),
    Ratio(String),
    Char(char),
    Str(String),
    Regex(String),
    Symbolic(f64),        // ##Inf→INFINITY  ##-Inf→NEG_INFINITY  ##NaN→NAN

    // Identifiers
    Symbol(String),
    Keyword(String),
    AutoKeyword(String),
    AutoSymbol(String),   // no surface syntax; symbol key of an auto-resolved map

    // Collections
    List(Vec<Form>),
    Vector(Vec<Form>),
    Map(Vec<Form>),       // flat key/value pairs; length always even
    Set(Vec<Form>),

    // Wrapping reader macros
    Quote(Box<Form>),
    SyntaxQuote(Box<Form>),
    Unquote(Box<Form>),
    UnquoteSplice(Box<Form>),
    Deref(Box<Form>),
    Var(Box<Form>),                      // #'symbol
    Meta(Box<Form>, Box<Form>),          // raw meta-form, annotated-form

    // Dispatch forms
    AnonFn(Vec<Form>),                   // #(...)
    TaggedLiteral(String, Box<Form>),    // #tag form

    // Reader conditionals — all branches kept; evaluator filters by :cljrs (or legacy :rust)
    // clauses is flat: [keyword, form, keyword, form, …]
    ReaderCond { splicing: bool, clauses: Vec<Form> },
}
```

---

### `parser::Parser`

A recursive-descent parser that consumes `(Token, Span)` pairs from a `Lexer`
and produces `Form` nodes.

```rust
pub struct Parser { /* private */ }

impl Parser {
    /// Create a parser for `source` text labelled with `file`.
    pub fn new(source: String, file: String) -> Self

    /// Return the next form (skipping `#_` discards).
    /// Returns `Ok(None)` at EOF.
    pub fn parse_one(&mut self) -> CljxResult<Option<Form>>

    /// Parse all forms until EOF.
    pub fn parse_all(&mut self) -> CljxResult<Vec<Form>>

    /// Remove and return concrete forms consumed by `#_`.
    pub fn take_discarded_forms(&mut self) -> Vec<Form>
}

impl Iterator for Parser {
    type Item = CljxResult<Form>;
    // Yields None at EOF, Err on parse error.
}
```

#### `#_` discard semantics

`#_` consumes itself plus the next concrete form and produces nothing. Discards
can be chained: `[#_ #_ 1 2 3]` → `[3]` (the inner `#_` consumes `1`, then the
outer `#_` consumes `2`).

#### Reader conditionals

All branches of `#?(…)` and `#?@(…)` are parsed and stored as
`FormKind::ReaderCond { splicing, clauses }` with a flat `clauses` vec.  The
evaluator is responsible for filtering by the platform key `:cljrs` (or its
legacy alias `:rust`).

---

### `namespaced_map`

```rust
pub enum MapNs { Literal(String), CurrentNs, Alias(String) }

impl MapNs {
    pub fn parse(text: &str, auto: bool) -> Result<Self, String>
}

pub fn qualify_keys(ns: &MapNs, forms: Vec<Form>) -> Vec<Form>
```

`MapNs::parse` validates the prefix the lexer read after `#:` / `#::`. The JVM
reads it as an unqualified `Symbol`, so `#:foo/bar{…}`, `#:1{…}` and
`#:nil{…}` are read errors, and only the `#::` spellings may leave it empty.
The three legal shapes are the three variants, so an impossible
`(namespace, auto)` pair cannot be constructed.

`qualify_keys` rewrites the keys of the literal's body - one pure function over
an already-parsed map, holding no reader state, and total once the prefix is a
`MapNs`.

| Key in source | `#:adt{…}` | `#::{…}` | `#::al{…}` |
|---------------|-----------|---------|-----------|
| `:a` | `:adt/a` | `AutoKeyword("a")` | `AutoKeyword("al/a")` |
| `:other/a` | unchanged | unchanged | unchanged |
| `:_/a` | `:a` | `:a` | `:a` |
| `a` (symbol) | `adt/a` | `AutoSymbol("a")` | `AutoSymbol("al/a")` |
| `/` (symbol) | `adt//` | `AutoSymbol("/")` | `AutoSymbol("al//")` |
| `1`, `"s"`, … | unchanged | unchanged | unchanged |

Values are never touched - only even indices of the flat key/value vec. `/` is
a name, not a namespace separator, so it takes the map's namespace like any
other bare key.

The auto-resolved spellings lower to `FormKind::AutoKeyword` / `AutoSymbol`
rather than being resolved here, so `*ns*` and its aliases stay the evaluator's
business and namespace resolution lives in one place. Consumers that turn a
form into data or into IR resolve them first through
`cljrs_runtime::builtins::form::resolve_auto_forms`.

---

## Error construction

On any read or parse error the crate produces a `CljxError::ReadError`
containing the offending `Span` and the full source text, which miette uses to
render a pointed diagnostic in the terminal.

---

## Re-exports from `lib.rs`

```rust
pub use form::{Form, FormKind};
pub use namespaced_map::MapNs;
pub use lexer::Lexer;
pub use parser::Parser;
pub use token::Token;
```

---

## Dependencies

| Crate | Role |
|-------|------|
| `cljrs-types` (workspace) | `Span`, `CljxError`, `CljxResult` |
| `miette` (workspace) | `NamedSource` used in error construction. Types only — the `fancy` renderer is enabled by the `cljrs` binary, not here |
