//! Lower the Scala AST to a `fusevm::Chunk`.
//!
//! There is no bespoke VM or JVM here: statements and expressions emit fusevm
//! ops (`LoadInt`, `Add`, `GetVar`, `JumpIfFalse`, `CallBuiltin`, …) into a
//! `ChunkBuilder`, and fusevm runs the chunk on its three-tier Cranelift JIT.
//! Scala values ride the fusevm value model; the strict numeric hook in
//! `crate::host` supplies string `+` concatenation for the mixed operands the
//! VM's native arithmetic does not compute.
//!
//! Top-level bindings are addressed by name through `GetVar`/`SetVar`, while a
//! `def` body and a function literal each get a native `Op::Call` frame whose
//! parameters, captured upvalues and locals are frame slots, so this stays a
//! direct, readable lowering. Scala has no `break`/`continue`, so loops need no backpatch stack;
//! a `for` range snapshots its upper bound into a synthetic local, matching
//! Scala's evaluate-the-range-once semantics.

use crate::ast::*;
use crate::expected::{expect, expect_elements, is_wide, is_wrapper, library_args};
use crate::lexer::CONTEXT_ARROW;
use fusevm::{Chunk, ChunkBuilder, Op, Value};
use std::collections::{HashMap, HashSet, VecDeque};

mod harmonize;
mod shape;
pub(crate) use shape::{function_parts, parts};

/// The desugar target a `rust { ... }` block lowers to (see [`crate::rust_ffi`]).
const RUST_COMPILE: &str = "__rust_compile";

/// The synthetic call name `desugar_for` emits for a range generator inside a
/// collection comprehension (materialized to a `List` via [`crate::host::RANGE_LIST`]).
const RANGE_LIST_CALL: &str = "$range_list";

/// The parameter name of the identity lambda a `for (x <- w) yield x` maps with.
/// [`Compiler::dispatch_instance_method`] recognises it: a user-defined `map` is
/// not called for that comprehension.
const FOR_IDENTITY: &str = "$forid";

/// What [`Compiler::on_chain`] has worked out about one link of a chain.
#[derive(Default)]
struct Link {
    width: Option<NumTy>,
    ty: Option<Option<String>>,
    class: Option<Option<String>>,
    shape: Option<Option<String>>,
}

struct Compiler {
    b: ChunkBuilder,
    /// Distinguishes synthetic `for` upper-bound locals so nested loops do not
    /// alias one another.
    for_counter: u32,
    /// Distinguishes synthetic `match`-scrutinee locals so nested matches do not
    /// alias one another.
    match_counter: u32,
    /// Names the receiver temporary of a runtime-selected extension call.
    ext_counter: u32,
    /// Distinguishes synthetic `for … yield` result-array/length locals so
    /// nested comprehensions do not alias one another.
    yield_counter: u32,
    /// When true, a per-statement `DBG_LINE` marker is emitted before each
    /// statement (for `scala --dap`). Normal runs compile with `debug=false` and
    /// carry zero extra ops.
    debug: bool,
    /// True when the program contains a `rust { ... }` FFI block (a
    /// `__rust_compile` call). Only then does an unknown call name lower to a
    /// runtime FFI dispatch instead of a compile error — so non-FFI programs keep
    /// their exact "not found" compile-time diagnostic.
    has_ffi: bool,
    /// User-defined `def`s: `name → parameter count`. A call to one lowers to an
    /// `Op::Call` into the function's `sub_entry`; a bare reference to a
    /// zero-parameter one is a paren-less call (Scala allows `def x = …; x`).
    /// Anything else stays on the FFI/compile-error path.
    func_arity: HashMap<String, usize>,
    /// User-defined `def`s again, this time with the parameter NAMES and their
    /// [`ParamSig`]s plus the synthetic-capture count, which is everything
    /// [`Compiler::adapt_args`] needs to place named arguments, splice defaults,
    /// and collect a repeated parameter at a call site.
    func_sig: HashMap<String, (Vec<String>, Vec<ParamSig>, usize)>,
    /// Parameter names currently bound BY NAME (`x: => Int`). A read of one of
    /// these forces the thunk the caller passed, which is what makes a by-name
    /// argument re-evaluate at every use.
    by_name: HashSet<String>,
    /// Immutability of the bindings currently in scope: `name → is_val`.
    /// Reassigning a `val` (`true`) is a compile error (Scala rejects it too).
    /// Swapped out for a fresh map while a function body compiles so a `val`
    /// inside `main` cannot mask a `var` of the same name inside a `def`.
    vals: HashMap<String, bool>,
    /// What the width analysis knows about each binding in scope — see
    /// [`Width`]. Populated from a declared type (`val n: Long`, and a `def`
    /// parameter's mandatory annotation) or inferred from the initializer, and
    /// consulted by [`Compiler::num_ty`] to decide whether an arithmetic result
    /// wraps at 32 bits. Swapped out with [`Compiler::vals`] on entry to a
    /// function body, so one frame's widths never leak into another's.
    widths: HashMap<String, Width>,
    /// `Some` while compiling a function body: maps that function's local names
    /// (parameters, then `val`/`var`/`for` locals) to frame slot indices, so
    /// each call frame gets its own copies and recursion is correct. `None` in
    /// the top-level (`main`) scope, where every binding is a global addressed
    /// by `GetVar`/`SetVar`.
    scope: Option<Scope>,
    /// Every name bound at TOP LEVEL, i.e. every binding [`Compiler::declare_place`]
    /// gave a `Place::Global`. A nested body (a lambda, a `def`) sees a global by
    /// name — it is not a capture, so it has no frame slot, and `vals` was swapped
    /// out on entry. Without this set a call site inside such a body cannot tell
    /// `xs(i)` on a top-level `val` from a call to an undefined function, and
    /// rejects it. Reads never needed it: [`Compiler::resolve_place`] already
    /// falls back to `Place::Global`.
    global_binds: HashSet<String>,
    /// The entry body's top-level bindings a lambda captures BY VALUE (see
    /// [`entry_value_captures`]): immutable bindings introduced inside a
    /// nested block, loop or `for` — fresh per evaluation in Scala, one
    /// global here.
    entry_value_captures: HashSet<String>,
    /// Every callable name that declares at least one BY-NAME parameter — user
    /// `def`s, class methods and object methods alike.
    ///
    /// [`Compiler::adapt_args`] wraps a by-name argument in a synthetic
    /// [`Expr::Lambda`] while LOWERING the call, which is after [`boxed_vars`]
    /// has walked the AST. To that walk the argument still looks like an
    /// ordinary block in the caller's own frame, so a thunk that writes an
    /// enclosing `var` did not mark it for boxing and the write landed in the
    /// closure's copy of the slot: `def f(x: => Int) = x` called as
    /// `f({ c += 1; 2 })` inside a `def` left `c` at 0 where Scala answers 1.
    /// The set lets the walk recognise the position before the lambda exists.
    by_name_callees: HashSet<String>,
    /// For each `def` whose parameter DEFAULTS pass a binding by reference
    /// (`$ref(n)`, a lifted local `def` that assigns `n`), those names. A default
    /// is spliced in at the call, outside the body the boxing scan walks, so
    /// the scan consults this at every call of such a `def`.
    default_refs: HashMap<String, Vec<String>>,
    /// The widths a lambda literal's parameters take if one is lowered right
    /// now, positionally — set by [`Compiler::method`] from the receiver being
    /// traversed (`xs.map(x => …)` types `x` as the element of `xs`) and
    /// restored afterwards, so a nested traversal does not leak its element type
    /// into the enclosing one.
    lambda_param_widths: Vec<Width>,
    /// Lambda parameters bound for a static read of the lambda's BODY (see
    /// [`Compiler::method_elem_ty`]): consulted by [`Compiler::num_ty`] ahead
    /// of the bindings, innermost last. Interior mutability because the width
    /// analysis is otherwise a read-only walk.
    body_params: std::cell::RefCell<Vec<(String, Width)>>,
    /// The links of the receiver chains under analysis, with what is already
    /// known of each (see [`Compiler::on_chain`]).
    links: std::cell::RefCell<HashMap<*const Expr, Link>>,
    /// Every user `def`'s declared return width, by name. Scala infers a `def`'s
    /// result type from its body when the annotation is omitted; this frontend
    /// does not, so an unannotated `def` is absent here and its calls stay
    /// unnarrowed. Global, because [`crate::resolve`] has already hoisted every
    /// nested `def` into one flat namespace by the time this is built.
    def_widths: HashMap<String, NumTy>,
    /// What each `import`'s named selectors bind — see [`Program::imports`].
    /// Consulted only where a bare name resolved to nothing else.
    imports: HashMap<String, Vec<String>>,
    /// The `lazy val` bindings in scope. Their slot holds a CELL whose contents
    /// start as a thunk, so a read is a force rather than a load — see
    /// [`crate::host::LAZY_FORCE`]. Scoped like [`Self::vals`]: taken on entry
    /// to a body and restored on the way out.
    lazies: HashSet<String>,
    /// The implicit scope: `(name, declared type)` for every `implicit val` —
    /// see [`Compiler::implicit_args`].
    implicits: ImplicitScope,
    /// See [`Program::block_givens`].
    block_givens: HashSet<String>,
    /// Each user `def`'s type-parameter names, for the substitution
    /// [`Compiler::infer_type_args`] makes.
    func_type_params: HashMap<String, Vec<String>>,
    /// `extension` declarations — see [`Program::extensions`].
    extensions: Vec<(String, String, String)>,
    /// See [`Program::member_extensions`].
    member_extensions: Vec<MemberExtension>,
    /// See [`Program::class_tparams`].
    class_tparams: HashMap<String, Vec<String>>,
    /// Each constructor parameter's declared type, by class.
    class_param_tys: HashMap<String, Vec<Option<String>>>,
    /// See [`Program::implicit_classes`].
    implicit_classes: HashSet<String>,
    /// See [`Program::cond_givens`].
    cond_givens: Vec<CondGiven>,
    /// See [`Program::ctor_implicits`].
    ctor_implicits: HashMap<String, CtorImplicits>,
    /// Each class whose primary constructor has several parameter lists, and the
    /// length of its first (see [`ClassDecl::first_list`]).
    first_lists: HashMap<String, usize>,
    /// Implicit conversions — see [`Program::conversions`].
    conversions: Vec<Conversion>,
    /// Each user `def`'s declared return TYPE NAME, where it has one. Distinct
    /// from `def_widths`, which keeps only the numeric width and so cannot say
    /// `String`; naming the type is what lets one extension call chain into
    /// another (`5.sq.dbl`).
    func_ret_ty: HashMap<String, String>,
    /// The type of each `def` and member `val` that declares none, under the
    /// keys of [`Self::func_ret_ty`] (see [`Compiler::infer_results`]).
    inferred_ret: HashMap<String, String>,
    /// See the same-named field of [`Program`].
    parent_types: HashMap<String, Vec<String>>,
    /// The conversion to the declared return type of the body being lowered
    /// (`SF64` for `: Double`, `SF32` for `: Float`), applied to every value it
    /// returns: `def f(): Double = 3` answers `3.0`. `None` outside a `def` and
    /// in a lambda, which declares no return type.
    ret_conv: Option<Conv>,
    /// The declared return type of the `def` whose body is being compiled.
    ret_ty: Option<String>,
    /// The packages a WILDCARD `import` opened — see
    /// [`Compiler::imported_wildcard`].
    wildcards: Vec<Vec<String>>,
    /// Class metadata (`name → (ordered field names, is_case)`), for
    /// construction, `copy`, method dispatch, and constructor-pattern binding.
    classes: HashMap<String, ClassMeta>,
    /// Singleton `object` metadata (`name → members`), for static member
    /// dispatch (`Registry.greet(x)` / `Registry.name`).
    objects: HashMap<String, ObjMeta>,
    /// Class name → its companion object's internal name (`Pt` → `Pt$`).
    companions: HashMap<String, String>,
    /// Method name → `(runtime class tag, defining type)` pairs, for the runtime
    /// instance-method dispatch chain (`recv.m(...)`). The tag is the concrete
    /// class of the receiver; the defining type owns the `Owner$method`
    /// subroutine the call lands in, which differs whenever the method is
    /// inherited.
    method_index: HashMap<String, Vec<(String, String)>>,
    /// `Owner$method → its declared arities`, for every owner declaring that
    /// method MORE THAN ONCE — a Scala overload.
    ///
    /// The subroutine registry is keyed by NAME, and `Chunk::find_sub` takes the
    /// FIRST entry under a name, so two `def g`s in one class both registered as
    /// `C$g` would make every `g` call — whatever its argument count — land in
    /// whichever was written first, with no diagnostic anywhere. An overloaded
    /// name is therefore registered as `Owner$method$arity` instead (see
    /// [`Compiler::sub_name`]), which is the only key the call site can pick
    /// from what it statically knows.
    overloads: HashMap<String, Vec<usize>>,
    /// How many parameters each class/object method declares, keyed the same way
    /// as [`Self::overloads`] (`Owner$method`) and holding only the names that
    /// declare exactly ONE arity — which is what makes a method value's shape
    /// knowable without a type system. See [`Compiler::method_value`].
    member_arity: HashMap<String, usize>,
    /// The declared type of each member method's FIRST parameter, by
    /// `Owner$method` name — what an extractor's `unapply` accepts.
    member_first_param_ty: HashMap<String, String>,
    /// Whether any declared type overrides `toString` (or `getMessage`, which a
    /// user throwable renders through). When none does, a `+`
    /// with a `String` operand keeps the raw `Op::Add` lowering it always had
    /// (see [`Compiler::concat_operand`]).
    has_user_tostring: bool,
    /// Whether any declared class overrides `equals`. When one does, `==`/`!=`
    /// lower to the `SEQ_VM`/`SNE_VM` builtins that can run it; otherwise they
    /// keep `Op::NumEq`/`Op::NumNe`.
    has_user_equals: bool,
    /// Whether the program builds a collection under an explicit ordering
    /// (`TreeSet(…)(using ord)` — the only source of one). Without it no
    /// collection's `+`/`-` can run user code, so [`Compiler::may_be_collection`]
    /// routes nothing and every `+`/`-` keeps the native op.
    has_explicit_ordering: bool,
    /// `Some((name, fields))` while compiling a class method: the enclosing
    /// class's name and field-name set, so a bare identifier naming a field
    /// resolves to `this.field` and a bare sibling-method call to `this.m(...)`.
    current_class: Option<(String, HashSet<String>)>,
    /// `Some(name)` while compiling an `object`'s method (or its `val` inits), so
    /// a bare identifier naming one of the object's `val`s resolves to the
    /// `Name.val` global and a bare method call to `Name$method`.
    current_object: Option<String>,
    /// The entry `object`'s name when the code being lowered is one of ITS
    /// members — the `extends App` body, `def main`, or a helper `def` declared
    /// inside it — so `this` there is that singleton. `None` for a top-level
    /// `def` (a member of the synthetic package object, not the entry), for a
    /// `@main` entry, and wherever [`Self::current_class`] or
    /// [`Self::current_object`] names a closer receiver.
    entry_this: Option<String>,
    /// Distinguishes synthetic method-dispatch / constructor-pattern temporaries.
    obj_counter: u32,
    /// Where the VALUE of the compound assignment being lowered must be left —
    /// `Some` only while an [`Expr::CompoundAssign`] is being compiled, `None`
    /// in the ordinary statement forms, which discard it.
    ///
    /// It is a slot rather than the stack top because the value is decided by a
    /// RUN-TIME branch: the `op=` member half answers the receiver, the
    /// `x = x op e` half answers `()` (SLS 6.12.4), and the two rejoin only
    /// after the write-back each half does or does not need. Each half stores
    /// its own answer here and the reader loads it once, past the merge.
    assign_result: Option<Place>,
    /// Lambda bodies discovered while lowering, awaiting emission as subroutine
    /// regions (drained after `main` + the class/object/function subs; draining a
    /// closure may enqueue further nested closures).
    pending_closures: VecDeque<PendingClosure>,
    /// Monotonic id for synthetic closure body names (`$closure_0`, …).
    closures_seen: u32,
    /// True when the program contains a `try` anywhere. Only then are the
    /// per-statement unwind checks emitted, so an exception-free program keeps
    /// byte-identical bytecode (and its speed).
    has_try: bool,
    /// The singleton `object`s initialized LAZILY, on first access, as Scala
    /// initializes every `object`: those whose body runs anything but literal
    /// `val`s. Each has an `Obj$clinit` subroutine and an `Obj$init` flag, and
    /// every access from outside the object runs [`Compiler::emit_object_guard`].
    lazy_objects: HashSet<String>,
    /// The abstract method of every user trait that has exactly one — a SAM
    /// type, which a function literal converts to (`val s: Show[Int] = x =>
    /// …`). A call of one of these names on a receiver that turns out to be a
    /// function value at run time is that function's application (see
    /// [`crate::host::SAM_PREFIX`]).
    sam_methods: HashSet<String>,
    /// Whether the body currently being emitted is a LAMBDA body. A `return`
    /// there is non-local (it belongs to the enclosing `def`), so it lowers to
    /// `NLR_RAISE` + the unwind walk rather than a frame-local `ReturnValue`.
    in_lambda: bool,
    /// Whether the program builds a mutable collection anywhere — see
    /// [`body_has_mutable`].
    has_mutable: bool,
    /// Where a pending exception unwinds to from the statement currently being
    /// compiled — innermost last. Empty means top level (abort the run).
    unwind: Vec<UnwindFrame>,
    /// Distinguishes synthetic `try`-result locals so nested `try`s do not alias.
    try_counter: u32,
}

/// Where the unwind check emitted after a statement jumps when an exception is
/// in flight. Each variant corresponds to one enclosing construct, and they
/// compose: a raise inside a loop inside a `def` inside a `try` breaks the loop,
/// returns from the frame, then lands in the `catch` dispatch.
#[derive(Clone, Copy, PartialEq)]
enum UnwindKind {
    /// Into the enclosing `try`'s `catch` dispatch (or, for a handler body, past
    /// the handlers into its `finally`).
    Try,
    /// Out of the enclosing loop; the check after the loop statement continues
    /// the walk outward.
    Loop,
    /// Out of the enclosing `def`/method frame. This is the frame a non-local
    /// return lands in: the check takes the parked return value (`NLR_TAKE`) and
    /// returns it, or returns `Unit` and leaves a real exception in flight.
    Def,
    /// Out of the enclosing LAMBDA frame, returning `Unit`. A lambda is not a
    /// method, so a non-local return passes straight through it — that is the
    /// whole point of routing `return` through the unwind path.
    Lambda,
}

/// One entry of [`Compiler::unwind`]: the target kind plus the forward jumps
/// awaiting patching to it. `Def` needs no jump list (it returns inline), but
/// carrying one uniformly keeps the push/pop protocol simple.
struct UnwindFrame {
    kind: UnwindKind,
    jumps: Vec<usize>,
}

/// A lambda body queued for emission as a subroutine region. `captures` are the
/// enclosing-frame locals it reads as upvalues (bound to slots after the
/// parameters); the enclosing class/object context is carried so a lambda that
/// reads a field or calls a sibling method lowers it the same way the method body
/// would.
struct PendingClosure {
    name_idx: u16,
    params: Vec<String>,
    captures: Vec<String>,
    /// The subset of `captures` that were BOXED in the enclosing frame, so the
    /// captured value is a cell handle and the body must read/write through it
    /// (see [`Scope::boxed`]).
    boxed: HashSet<String>,
    body: Expr,
    current_class: Option<(String, HashSet<String>)>,
    current_object: Option<String>,
    entry_this: Option<String>,
    /// The enclosing body's by-name parameters. A closure written inside a `def`
    /// can read one, and the read must still force the thunk, so the set travels
    /// with the queued body instead of being read from the compiler's cursor
    /// (which has long since moved on by the time the body is emitted).
    by_name: HashSet<String>,
    /// The enclosing body's `lazy val`s, for the same reason: a closure that
    /// reads one captures its cell, and the read must force it.
    lazies: HashSet<String>,
    /// The enclosing scope's numeric widths, captured when the body was queued.
    /// A lambda body compiles with a fresh scope, so without this an enclosing
    /// `var n = 0` would lose its `Int` width the moment a closure touched it and
    /// `xs.foreach(_ => n += 1)` would stop wrapping.
    widths: HashMap<String, Width>,
    /// The widths of this lambda's own PARAMETERS, positionally, as inferred at
    /// the call site that took the lambda: `xs.map(x => …)` types `x` as the
    /// element of `xs`. A parameter with no inferred width shadows any enclosing
    /// binding of the same name with [`NumTy::Unknown`] rather than inheriting it.
    param_widths: Vec<Width>,
    /// The implicit scope at the lambda site. A `using` parameter of the
    /// enclosing `def` is a given inside the lambda too (`xs.reduce((a, b) =>
    /// summon[Ord[A]]…)`), and the body is emitted long after that `def`'s scope
    /// was restored, so the scope travels with it — and each local given is
    /// captured, so the name it resolves to is bound in the closure frame.
    implicits: ImplicitScope,
}

/// Compile-time class shape.
struct ClassMeta {
    /// Instance fields in record order: this class's own constructor parameters
    /// first (so a `case class`'s derived members read the right prefix), then
    /// the fields inherited from its linearized supertypes, then its own body
    /// `val`/`var`s. Names appearing twice collapse to one field.
    field_names: Vec<String>,
    /// Primary-constructor arity (the `new`/`apply`/`unapply` argument count —
    /// the leading prefix of `field_names`).
    arity: usize,
    /// The names of the BY-NAME constructor parameters (`class C(v: => Int)`).
    ///
    /// Their slot and their field hold the caller's THUNK rather than a value,
    /// and every read of the name runs it again — which is the whole of what
    /// by-name means and what was wrong before: the argument was evaluated once,
    /// at construction, so `class H(v: => Int) { def get = v }` answered the same
    /// number for every `get` where Scala answers a new one each time.
    ///
    /// Scala rejects `val`/`var` on such a parameter, and so rejects it on a
    /// `case class` entirely, so the thunk can never escape as a member, a
    /// `toString` component or a constructor-pattern binding.
    by_name_params: Vec<String>,
    /// The last constructor parameter is repeated (`xs: Int*`).
    vararg: bool,
    /// Each primary-constructor parameter's DEFAULT, same order and length as
    /// the arity prefix; `None` where it has none. Spliced at the construction
    /// site by [`Compiler::adapt_ctor_args`], which is where Scala evaluates it.
    param_defaults: Vec<Option<Expr>>,
    /// `case class` → structural semantics + companion `apply`/`unapply`/`copy`.
    is_case: bool,
    /// `trait` → no constructor is emitted and it cannot be instantiated.
    is_trait: bool,
    /// The linearization *excluding* this type: supertypes nearest first.
    supers: Vec<String>,
    /// The DIRECT parents, in `extends P with T` order — the only types a
    /// static `super[T]` may name.
    parents: Vec<String>,
    /// Every method name an instance of this type responds to, own and
    /// inherited (abstract declarations included — they are dispatched, not
    /// called directly).
    responds: HashSet<String>,
    /// The method names this type *implements* itself — the `Owner$method`
    /// subroutines it owns, which is what `super.m` resolves against.
    own_methods: HashSet<String>,
    /// The declared numeric width of every member — fields (constructor
    /// parameters and body `val`/`var`s) and methods (by return type), own and
    /// inherited. This is what types `c.n * 2` at a use site, and it is what
    /// keeps a user member named like a stdlib one (`size`, `count`, `length`)
    /// from being typed by the stdlib's rule. A member present here with
    /// [`NumTy::Unknown`] is a member whose type is declared but is not integer.
    member_widths: HashMap<String, NumTy>,
    /// The declared-type conversion of every FIELD whose type has one (see
    /// [`declared_conv`]), own and inherited — what an assignment to
    /// `var w: Double` applies, as its declaration did.
    field_convs: HashMap<String, Conv>,
    /// The declared type (base name) of each constructor field, which is what
    /// gives a bare field reference inside the class its CLASS (`s.show` on a
    /// field `s: Show[A]` is that trait's method).
    field_types: HashMap<String, String>,
    /// The class of the program each method answers an instance of, by its
    /// declared return type, own and inherited.
    result_classes: HashMap<String, String>,
    /// The fields a self type puts in scope: read through `this`, but not part
    /// of this type's own record.
    self_fields: HashSet<String>,
}

/// Compile-time singleton-object shape.
struct ObjMeta {
    /// `val`/`var` member names (accessed as the `Name.val` global).
    vals: HashSet<String>,
    /// `def` member names, own and inherited (dispatched to the owning type's
    /// `Owner$method` subroutine).
    methods: HashSet<String>,
    /// `case object` → structural semantics (so two `None`s compare equal).
    is_case: bool,
    /// The linearization excluding the object itself.
    supers: Vec<String>,
    /// The direct parents (see [`ClassMeta::parents`]).
    parents: Vec<String>,
    /// The declared numeric width of each member — a `def`'s return type, a
    /// `val`'s annotation or its literal initializer. The object counterpart of
    /// `ClassMeta::member_widths`, and the reason `O.f(1)` is typed by `def
    /// f(x: Float): Float` rather than left unproven. An `object`'s methods were
    /// the one member shape in the program with no width at all.
    member_widths: HashMap<String, NumTy>,
}

/// Scala's class linearization of `name` (SLS 5.1.2): the type itself, then
/// `L(Pn) +: … +: L(P1)` over its parents `P1 with … with Pn`, where `a +: b`
/// is the elements of `a` not in `b`, followed by `b`. A type shared by
/// several parents therefore lands AFTER all of them — `class C extends B with
/// T1 with T2`, both traits extending `B`, is `C, T2, T1, B` — which is the
/// order `super` walks in a stack of traits.
fn linearize(name: &str, parents: &HashMap<&str, &[String]>) -> Vec<String> {
    fn go(name: &str, parents: &HashMap<&str, &[String]>, depth: u32) -> Vec<String> {
        // A cyclic `extends` would otherwise recurse forever; the depth cap
        // makes a malformed hierarchy terminate instead of blowing the stack.
        let mut tail: Vec<String> = Vec::new();
        if depth <= 64 {
            for p in parents.get(name).copied().unwrap_or_default() {
                let lp = go(p, parents, depth + 1);
                let mut next: Vec<String> = lp.into_iter().filter(|t| !tail.contains(t)).collect();
                next.extend(tail);
                tail = next;
            }
        }
        tail.retain(|t| t != name);
        let mut out = vec![name.to_string()];
        out.extend(tail);
        out
    }
    go(name, parents, 0)
}

/// Give each `def` and `val` that declares no type the numeric one declared by
/// the member it overrides: beside `def area: Double`, `def area = s * s`
/// answers a `Double`.
fn inherit_results(
    classes: &mut [ClassDecl],
    objects: &mut [ObjectDecl],
    lin: &HashMap<String, Vec<String>>,
) {
    let mut declared: HashMap<(String, String), String> = HashMap::new();
    for c in classes.iter() {
        let defs = c.methods.iter().map(|m| (&m.name, &m.ret_ty));
        let vals = c.body.iter().filter_map(|s| match &s.kind {
            StmtKind::Local { name, ty, .. } => Some((name, ty)),
            _ => None,
        });
        for (name, ty) in defs.chain(vals) {
            if let Some(t) = ty.as_deref().filter(|t| is_numeric_type(t)) {
                declared.insert((c.name.clone(), name.clone()), t.to_string());
            }
        }
    }
    let inherit = |owner: &str, methods: &mut [Func], body: &mut [Stmt]| {
        let overridden = |name: &str| {
            let supers = lin[owner].iter().skip(1);
            supers
                .filter_map(|o| declared.get(&(o.clone(), name.to_string())))
                .next()
                .cloned()
        };
        for m in methods.iter_mut().filter(|m| m.ret_ty.is_none()) {
            m.ret_ty = overridden(&m.name);
        }
        for s in body {
            if let StmtKind::Local { name, ty, .. } = &mut s.kind {
                if ty.is_none() {
                    *ty = overridden(name);
                }
            }
        }
    };
    for c in classes {
        inherit(&c.name, &mut c.methods, &mut c.body);
    }
    for o in objects {
        inherit(&o.name, &mut o.methods, &mut o.body);
    }
}

fn is_numeric_type(ty: &str) -> bool {
    matches!(
        ty.trim(),
        "Int" | "Long" | "Double" | "Float" | "Short" | "Byte"
    )
}

/// A function body's local slot map (see [`Compiler::scope`]).
struct Scope {
    /// Local name → frame slot index.
    slots: HashMap<String, u16>,
    /// Next unused slot index (parameters take `0..arity`).
    next_slot: u16,
    /// The locals whose slot holds a heap CELL rather than the value itself,
    /// because a closure in this frame ASSIGNS them (see [`boxed_vars`]). Every
    /// read of one goes through `CELL_GET` and every write through `CELL_SET`;
    /// a capture takes the raw slot, which is what makes the write shared.
    boxed: HashSet<String>,
}

/// The scope a member `def`'s clauses replace while its body is compiled.
struct MemberClauses {
    by_name: HashSet<String>,
    implicits: ImplicitScope,
}

/// The givens visible where code is being compiled, as `(name, type)`, outermost
/// scope first: the program's own, then one scope per enclosing parameter clause
/// or block that declares some.
#[derive(Clone, Default)]
struct ImplicitScope {
    entries: Vec<(String, String)>,
    /// Where each nested scope begins in `entries`.
    starts: Vec<usize>,
}

impl std::ops::Deref for ImplicitScope {
    type Target = [(String, String)];
    fn deref(&self) -> &Self::Target {
        &self.entries
    }
}

impl ImplicitScope {
    /// Open a scope holding `givens`.
    fn nest(&mut self, givens: impl IntoIterator<Item = (String, String)>) {
        self.starts.push(self.entries.len());
        self.entries.extend(givens);
    }

    /// Put `given` in a scope of its own just outside the innermost one.
    fn nest_outside(&mut self, given: (String, String)) {
        let at = self.starts.pop().unwrap_or(self.entries.len());
        self.entries.insert(at, given);
        self.starts.extend([at, at + 1]);
    }

    /// Close the scopes opened since there were `depth`.
    fn unnest(&mut self, depth: usize) {
        if let Some(&start) = self.starts.get(depth) {
            self.entries.truncate(start);
            self.starts.truncate(depth);
        }
    }

    /// The program's own givens, outside every nested scope.
    fn outermost(&self) -> &[(String, String)] {
        &self.entries[..self.starts.first().copied().unwrap_or(self.entries.len())]
    }

    /// The givens of the nested scopes.
    fn nested(&self) -> &[(String, String)] {
        &self.entries[self.outermost().len()..]
    }

    /// The nested scopes, innermost first.
    fn scopes(&self) -> impl Iterator<Item = &[(String, String)]> {
        (0..self.starts.len()).rev().map(|i| {
            let end = self
                .starts
                .get(i + 1)
                .copied()
                .unwrap_or(self.entries.len());
            &self.entries[self.starts[i]..end]
        })
    }
}

/// Where a name lives: a frame slot (function-local) or a global.
#[derive(Clone, Copy)]
enum Place {
    Slot(u16),
    Global(u16),
}

/// Compile a parsed [`Program`]'s entry body to a runnable fusevm chunk.
pub fn compile(prog: &Program) -> Result<Chunk, String> {
    compile_inner(prog, false)
}

/// Compile with a per-statement `DBG_LINE` marker before each statement, on the
/// statement's source line, so the DAP adapter can stop on breakpoints and step.
/// The marker is `CallBuiltin(DBG_LINE, 0)` followed by a `Pop` to stay stack
/// balanced (the builtin returns `Unit`); it never runs under the tracing JIT
/// (see `crate::run_chunk_debug`), so hot loops keep their markers.
pub fn compile_debug(prog: &Program) -> Result<Chunk, String> {
    compile_inner(prog, true)
}

/// `value.isInstanceOf[ty]`.
fn is_instance_of(value: &Expr, ty: &str) -> Expr {
    Expr::Method {
        recv: Box::new(value.clone()),
        name: "isInstanceOf".to_string(),
        args: vec![Expr::Str(ty.to_string())],
        line: 0,
    }
}

/// What an extension call reaches: a hoisted `extension` body, or the method of
/// a type-class instance.
enum ExtensionTarget {
    Def(String),
    Instance(Expr),
}

fn compile_inner(prog: &Program, debug: bool) -> Result<Chunk, String> {
    // The FFI path fires on a `rust { ... }` block anywhere — main or a `def`.
    let has_ffi = body_has_ffi(&prog.main) || prog.functions.iter().any(|f| body_has_ffi(&f.body));
    let func_arity = prog
        .functions
        .iter()
        .map(|f| (f.name.clone(), f.params.len()))
        .collect();
    let mut func_sig: HashMap<String, (Vec<String>, Vec<ParamSig>, usize)> = prog
        .functions
        .iter()
        .map(|f| {
            (
                f.name.clone(),
                (f.params.clone(), f.sig.clone(), f.captured),
            )
        })
        .collect();
    // Method calls dispatch dynamically, so the callee behind `o.m(arg)` is not
    // known here; the name is matched against every `def` in the unit instead,
    // which over-approximates. Over-boxing a `var` is correct (the reads and
    // writes simply go through a cell) — under-boxing is the silent wrong
    // answer, so the approximation errs that way deliberately.
    let by_name_callees: HashSet<String> = prog
        .functions
        .iter()
        .chain(prog.classes.iter().flat_map(|c| c.methods.iter()))
        .chain(prog.objects.iter().flat_map(|o| o.methods.iter()))
        .filter(|f| f.sig.iter().any(|p| p.by_name))
        .map(|f| f.name.clone())
        // A CLASS with a by-name constructor parameter is a by-name callee too:
        // `new C(e)` passes `e` as a thunk exactly as `f(e)` does.
        .chain(
            prog.classes
                .iter()
                .filter(|c| c.param_by_name.iter().any(|b| *b))
                .map(|c| c.name.clone()),
        )
        .collect();
    let default_refs: HashMap<String, Vec<String>> = prog
        .functions
        .iter()
        .filter_map(|f| {
            let names: Vec<String> = f
                .sig
                .iter()
                .filter_map(|p| p.default.as_ref())
                .flat_map(ref_captures_in)
                .collect();
            (!names.is_empty()).then(|| (f.name.clone(), names))
        })
        .collect();

    // Classes to emit constructors/methods for: the user's, plus the built-in
    // `Option` support (`Some(value)`), unless the user redefined them.
    let mut classes: Vec<ClassDecl> = prog.classes.clone();
    if !classes.iter().any(|c| c.name == "Some") {
        classes.push(builtin_some());
    }
    // `Either`'s two cases, so `Right(v)` / `case Left(e) =>` and the
    // `Option.toRight`/`toLeft` results all round-trip through one record shape.
    // `Either`'s two cases and `scala.util.Try`'s, so `Right(v)` /
    // `case Left(e) =>` / `case Success(v) =>` and the `Option.toRight`/`toLeft`
    // results all round-trip through one record shape. `Try` itself is not a
    // class here: `Try(e)` is a compiler desugar onto these two (see
    // [`try_factory`] in the parser).
    for (name, field) in [
        ("Left", "value"),
        ("Right", "value"),
        ("Success", "value"),
        ("Failure", "exception"),
        // `scala.collection.Searching`'s two results, which `xs.search(e)`
        // answers.
        ("Found", "foundIndex"),
        ("InsertionPoint", "insertionPoint"),
    ] {
        if !classes.iter().any(|c| c.name == name) {
            let mut cd = builtin_case1(name, field);
            // `SearchResult.insertionPoint` is abstract; a `Found` answers its
            // own index.
            if name == "Found" {
                cd.methods.push(Func {
                    name: "insertionPoint".to_string(),
                    params: Vec::new(),
                    sig: Vec::new(),
                    type_params: Vec::new(),
                    ret_ty: None,
                    captured: 0,
                    body: vec![Stmt {
                        line: 0,
                        kind: StmtKind::Expr(Expr::Var(field.to_string())),
                    }],
                    is_abstract: false,
                });
            }
            classes.push(cd);
        }
    }
    // Built-in `None` case object, unless redefined.
    let mut objects: Vec<ObjectDecl> = prog.objects.clone();
    if !objects.iter().any(|o| o.name == "None") {
        objects.push(builtin_none());
    }
    // A COMPANION — an `object` sharing its name with a `class`/`trait` — is
    // a distinct singleton, and the JVM names it `Pt$`. So does this: every
    // table here is keyed by type name, and left as `Pt` the singleton took
    // over the class's runtime tag (its methods vanished — `value plus is not a
    // member of Pt`) and their `Pt$m` subroutines collided. `Pt.m` and a bare
    // `Pt(…)` that means the companion's `apply` are routed to `Pt$` through
    // [`Compiler::companions`].
    let mut companions: HashMap<String, String> = HashMap::new();
    for o in objects.iter_mut() {
        if classes.iter().any(|c| c.name == o.name) {
            let renamed = format!("{}$", o.name);
            companions.insert(std::mem::replace(&mut o.name, renamed.clone()), renamed);
        }
    }

    // Linearize the declared types, then index class shapes with their inherited
    // fields and the method → (runtime tag, defining type) dispatch table.
    let parents: HashMap<&str, &[String]> = classes
        .iter()
        .map(|c| (c.name.as_str(), c.parents.as_slice()))
        .chain(
            objects
                .iter()
                .map(|o| (o.name.as_str(), o.parents.as_slice())),
        )
        .collect();
    let lin: HashMap<String, Vec<String>> = parents
        .keys()
        .map(|n| (n.to_string(), linearize(n, &parents)))
        .collect();
    drop(parents);
    inherit_results(&mut classes, &mut objects, &lin);
    inherit_into_objects(&mut objects, &classes, &lin);
    let by_name: HashMap<&str, &ClassDecl> = classes.iter().map(|c| (c.name.as_str(), c)).collect();

    let mut class_meta = HashMap::new();
    for cd in &classes {
        let mro = &lin[&cd.name];
        let mut field_names = cd.params.clone();
        // Inherited fields, base-most first, then this class's body fields.
        for anc in mro.iter().skip(1).rev() {
            if let Some(p) = by_name.get(anc.as_str()) {
                for f in &p.field_names {
                    if !field_names.contains(f) {
                        field_names.push(f.clone());
                    }
                }
            }
        }
        for f in &cd.field_names {
            if !field_names.contains(f) {
                field_names.push(f.clone());
            }
        }
        // A class extending a JDK throwable carries that throwable's state in
        // one hidden field, after every field a program can name.
        if throwable_base(cd, &by_name).is_some() {
            field_names.push(crate::host::THROWABLE_FIELD.to_string());
        }
        let responds = mro
            .iter()
            .filter_map(|a| by_name.get(a.as_str()))
            .flat_map(|p| p.methods.iter().map(|m| m.name.clone()))
            .collect();
        // Member widths, base-most first so a subclass override wins. These are
        // read whenever the receiver's class is known — at a use site (`c.n * 2`)
        // and for the bare field references inside the class's own methods.
        let mut field_convs = HashMap::new();
        let mut member_widths = HashMap::new();
        let mut field_types: HashMap<String, String> = HashMap::new();
        let mut result_classes = HashMap::new();
        for anc in mro.iter().rev().filter_map(|a| by_name.get(a.as_str())) {
            for (p, ty) in anc.params.iter().zip(&anc.param_tys) {
                member_widths.insert(p.clone(), declared_width(ty.as_deref().unwrap_or("")));
                if let Some(t) = ty {
                    field_types.insert(p.clone(), base_type(t));
                }
                if let Some(c) = declared_conv(ty.as_deref()) {
                    field_convs.insert(p.clone(), c);
                }
            }
            for c in &anc.captures {
                member_widths.insert(
                    c.name.clone(),
                    declared_width(c.ty.as_deref().unwrap_or("")),
                );
                if let Some(t) = &c.ty {
                    field_types.insert(c.name.clone(), base_type(t));
                }
            }
            for s in &anc.body {
                if let StmtKind::Local { name, ty, init, .. } = &s.kind {
                    if let Some(c) = declared_conv(ty.as_deref()) {
                        field_convs.insert(name.clone(), c);
                    }
                    // A field's own initializer types it when no annotation
                    // does, exactly as `val n = 0` types a local.
                    let w = match ty {
                        Some(t) => declared_width(t),
                        None => init.as_ref().map_or(NumTy::Unknown, literal_width),
                    };
                    member_widths.insert(name.clone(), w);
                    let class = match (ty, init) {
                        (Some(t), _) => Some(base_type(t)),
                        (None, Some(Expr::New { name, .. })) => Some(name.clone()),
                        _ => None,
                    };
                    if let Some(t) = class {
                        field_types.insert(name.clone(), t);
                    }
                }
            }
            for m in &anc.methods {
                match m
                    .ret_ty
                    .as_deref()
                    .map(base_type)
                    .or_else(|| built_class(&m.body))
                {
                    Some(t) if by_name.contains_key(t.as_str()) => {
                        result_classes.insert(m.name.clone(), t);
                    }
                    _ => {
                        result_classes.remove(&m.name);
                    }
                }
                member_widths.insert(
                    m.name.clone(),
                    declared_width(m.ret_ty.as_deref().unwrap_or("")),
                );
            }
        }
        class_meta.insert(
            cd.name.clone(),
            ClassMeta {
                field_names,
                arity: cd.params.len(),
                by_name_params: cd
                    .params
                    .iter()
                    .zip(&cd.param_by_name)
                    .filter(|(_, by)| **by)
                    .map(|(p, _)| p.clone())
                    .collect(),
                vararg: cd
                    .param_tys
                    .last()
                    .and_then(|t| t.as_deref())
                    .is_some_and(|t| t.ends_with('*')),
                param_defaults: cd.param_defaults.clone(),
                is_case: cd.is_case,
                is_trait: cd.is_trait,
                supers: mro[1..].to_vec(),
                parents: cd.parents.clone(),
                responds,
                member_widths,
                field_convs,
                field_types,
                result_classes,
                self_fields: HashSet::new(),
                own_methods: cd
                    .methods
                    .iter()
                    .filter(|m| !m.is_abstract)
                    .map(|m| m.name.clone())
                    .collect(),
            },
        );
    }
    // A self type (`this: T =>`) puts `T`'s members in scope in the template.
    for (owner, types) in &prog.self_types {
        let mut fields = HashSet::new();
        let mut methods = HashSet::new();
        for t in types.iter().filter_map(|t| lin.get(t)).flatten() {
            if let Some(cd) = by_name.get(t.as_str()) {
                fields.extend(cd.params.iter().chain(&cd.field_names).cloned());
                methods.extend(cd.methods.iter().map(|m| m.name.clone()));
            }
        }
        if let Some(meta) = class_meta.get_mut(owner) {
            meta.responds.extend(methods);
            meta.self_fields = fields;
        }
    }
    // Index singleton objects.
    let mut obj_meta = HashMap::new();
    for od in &objects {
        let vals = od
            .body
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Local { name, .. } => Some(name.clone()),
                _ => None,
            })
            .collect();
        // The singleton's `def`s, its own plus whatever `inherit_into_objects`
        // spliced in from its supertypes.
        let methods: HashSet<String> = od.methods.iter().map(|m| m.name.clone()).collect();
        // The same two rules `ClassMeta::member_widths` uses, over the members
        // `inherit_into_objects` has already spliced in.
        let mut member_widths = HashMap::new();
        for s in &od.body {
            if let StmtKind::Local { name, ty, init, .. } = &s.kind {
                let w = match ty {
                    Some(t) => declared_width(t),
                    None => init.as_ref().map_or(NumTy::Unknown, literal_width),
                };
                member_widths.insert(name.clone(), w);
            }
        }
        for m in &od.methods {
            member_widths.insert(
                m.name.clone(),
                declared_width(m.ret_ty.as_deref().unwrap_or("")),
            );
        }
        obj_meta.insert(
            od.name.clone(),
            ObjMeta {
                vals,
                methods,
                is_case: od.is_case,
                supers: lin[&od.name][1..].to_vec(),
                parents: od.parents.clone(),
                member_widths,
            },
        );
    }

    // Runtime method table: for every *instantiable* type, the subroutine that
    // owns each method it responds to. A method declared once and never
    // inherited keeps a single entry, so the emitted dispatch is what it was.
    let mut method_index: HashMap<String, Vec<(String, String)>> = HashMap::new();
    for tag in lin.keys() {
        // Traits are never a runtime tag: only their concrete subtypes are.
        if by_name.get(tag.as_str()).is_some_and(|c| c.is_trait) {
            continue;
        }
        // A singleton dispatches only its own `def`s (see `obj_meta` above).
        if let Some(o) = objects.iter().find(|o| &o.name == tag) {
            for m in &o.methods {
                method_index
                    .entry(m.name.clone())
                    .or_default()
                    .push((tag.clone(), tag.clone()));
            }
            continue;
        }
        let mut seen: HashSet<&str> = HashSet::new();
        for owner in &lin[tag] {
            let Some(od) = by_name.get(owner.as_str()) else {
                continue;
            };
            for m in &od.methods {
                // An abstract declaration still *reserves* the name, so a
                // subtype's override is not shadowed by a later supertype.
                if seen.insert(&m.name) && !m.is_abstract {
                    method_index
                        .entry(m.name.clone())
                        .or_default()
                        .push((tag.clone(), owner.clone()));
                }
            }
        }
    }
    for v in method_index.values_mut() {
        v.sort();
    }

    // Overload table. Built from exactly the method lists the emission loop
    // below walks — a class's own concrete `def`s, and an object's after
    // `inherit_into_objects` has spliced in the supertype ones it does not
    // already have — so every subroutine actually emitted is accounted for.
    let mut overloads: HashMap<String, Vec<usize>> = HashMap::new();
    let mut member_arity: HashMap<String, usize> = HashMap::new();
    let mut member_first_param_ty: HashMap<String, String> = HashMap::new();
    let declared = classes
        .iter()
        .map(|cd| {
            let ms: Vec<&Func> = cd.methods.iter().filter(|m| !m.is_abstract).collect();
            (&cd.name, ms)
        })
        .chain(
            objects
                .iter()
                .map(|od| (&od.name, od.methods.iter().collect())),
        );
    for (owner, methods) in declared {
        let mut arities: HashMap<&str, Vec<usize>> = HashMap::new();
        for m in methods {
            if let Some(Some(ty)) = m.sig.first().map(|p| p.ty.clone()) {
                member_first_param_ty.insert(method_sub_name(owner, &m.name), ty);
            }
            let seen = arities.entry(m.name.as_str()).or_default();
            // Same name AND same arity: `Owner$m$n` would collide exactly as
            // `Owner$m` did, so nothing here can tell the two apart. Scala picks
            // by parameter TYPE, which this frontend does not model — say so
            // rather than silently run the first one.
            if seen.contains(&m.params.len()) {
                return Err(format!(
                    "scalars: {owner} declares `{}` twice with {} parameter(s); \
                     overloads differing only in parameter type are not supported",
                    m.name,
                    m.params.len()
                ));
            }
            seen.push(m.params.len());
        }
        for (name, ars) in arities {
            if ars.len() > 1 {
                overloads.insert(method_sub_name(owner, name), ars);
            } else {
                member_arity.insert(method_sub_name(owner, name), ars[0]);
            }
        }
    }
    // A trait's ABSTRACT methods carry an arity too, and it is the only one a
    // value typed by the trait can be asked for: `def chain[A](xs: List[A])(using
    // sh: Sh[A]) = xs.map(sh.s)` names `Sh.s`, never an implementation. They are
    // excluded from the loop above because nothing emits a subroutine for them,
    // so they are added here — for `member_arity` only, which no emission reads.
    for cd in &classes {
        for m in cd.methods.iter().filter(|m| m.is_abstract) {
            member_arity
                .entry(method_sub_name(&cd.name, &m.name))
                .or_insert(m.params.len());
        }
    }
    // Every member `def` that is not overloaded, keyed by its `Owner$m`
    // subroutine name, joins the signature tables a `def` call is adapted from,
    // so a METHOD call gets the same named arguments, defaults and implicit
    // clauses (see [`Compiler::member_call_key`]). No `def` name contains a `$`,
    // so the keys cannot collide with a top-level function.
    let mut member_type_params: Vec<(String, Vec<String>)> = Vec::new();
    let mut member_ret_ty: Vec<(String, String)> = Vec::new();
    let members = classes
        .iter()
        .map(|cd| (&cd.name, &cd.methods))
        .chain(objects.iter().map(|od| (&od.name, &od.methods)));
    for (owner, methods) in members {
        for m in methods {
            let key = method_sub_name(owner, &m.name);
            if overloads.contains_key(&key) {
                continue;
            }
            func_sig
                .entry(key.clone())
                .or_insert_with(|| (m.params.clone(), m.sig.clone(), m.captured));
            member_ret_ty.extend(m.ret_ty.clone().map(|t| (key.clone(), t)));
            member_type_params.push((key, m.type_params.clone()));
        }
    }

    let mut c = Compiler {
        b: ChunkBuilder::new(),
        for_counter: 0,
        match_counter: 0,
        ext_counter: 0,
        yield_counter: 0,
        debug,
        has_ffi,
        func_arity,
        func_sig,
        by_name_callees,
        default_refs,
        by_name: HashSet::new(),
        vals: HashMap::new(),
        widths: HashMap::new(),
        lambda_param_widths: Vec::new(),
        body_params: std::cell::RefCell::new(Vec::new()),
        links: std::cell::RefCell::new(HashMap::new()),
        def_widths: prog
            .functions
            .iter()
            .filter_map(|f| {
                let t = f.ret_ty.as_deref()?;
                Some((f.name.clone(), declared_width(t)))
            })
            .collect(),
        scope: None,
        global_binds: HashSet::new(),
        entry_value_captures: entry_value_captures(&prog.main),
        classes: class_meta,
        objects: obj_meta,
        companions: companions.clone(),
        method_index,
        overloads,
        member_arity,
        member_first_param_ty,
        imports: prog.imports.clone(),
        wildcards: prog.import_wildcards.clone(),
        lazies: HashSet::new(),
        implicits: ImplicitScope {
            entries: prog.implicits.clone(),
            starts: Vec::new(),
        },
        block_givens: prog.block_givens.clone(),
        extensions: prog.extensions.clone(),
        member_extensions: prog.member_extensions.clone(),
        class_tparams: prog.class_tparams.clone(),
        class_param_tys: classes
            .iter()
            .map(|c| (c.name.clone(), c.param_tys.clone()))
            .collect(),
        implicit_classes: prog.implicit_classes.iter().cloned().collect(),
        cond_givens: prog.cond_givens.clone(),
        ctor_implicits: prog.ctor_implicits.clone(),
        first_lists: prog
            .classes
            .iter()
            .filter_map(|c| Some((c.name.clone(), c.first_list?)))
            .collect(),
        conversions: prog.conversions.clone(),
        func_ret_ty: prog
            .functions
            .iter()
            .filter_map(|f| f.ret_ty.clone().map(|t| (f.name.clone(), t)))
            .chain(member_ret_ty)
            .collect(),
        inferred_ret: HashMap::new(),
        parent_types: prog.parent_types.clone(),
        ret_conv: None,
        ret_ty: None,
        func_type_params: prog
            .functions
            .iter()
            .map(|f| (f.name.clone(), f.type_params.clone()))
            .chain(member_type_params)
            .collect(),
        has_user_tostring: classes
            .iter()
            .flat_map(|cd| cd.methods.iter())
            .chain(objects.iter().flat_map(|od| od.methods.iter()))
            // A user throwable renders through an overridden `getMessage`.
            .any(|m| {
                matches!(
                    m.name.as_str(),
                    "toString" | "getMessage" | "getLocalizedMessage"
                )
            }),
        has_user_equals: classes
            .iter()
            .flat_map(|cd| cd.methods.iter())
            .any(|m| m.name == "equals" && m.params.len() == 1),
        current_class: None,
        current_object: None,
        entry_this: None,
        obj_counter: 0,
        assign_result: None,
        pending_closures: VecDeque::new(),
        closures_seen: 0,
        // Scan once up front: the unwind checks cost two ops per statement, so
        // they are emitted only for programs that can actually catch.
        // A `return` inside a lambda, and any `return` that must run a
        // `finally` on the way out, both travel the unwind path — so a program
        // with either needs the per-statement checks even without a `try`.
        has_try: program_any(prog, &classes, &objects, body_has_try)
            || program_any(prog, &classes, &objects, body_has_lambda_return),
        has_explicit_ordering: program_any(prog, &classes, &objects, body_has_explicit_ordering),
        sam_methods: classes
            .iter()
            .filter(|c| c.is_trait)
            .filter_map(|c| {
                match c
                    .methods
                    .iter()
                    .filter(|m| m.is_abstract)
                    .collect::<Vec<_>>()[..]
                {
                    [m] => Some(m.name.clone()),
                    _ => None,
                }
            })
            .collect(),
        lazy_objects: objects
            .iter()
            .filter(|o| !o.body.iter().all(is_literal_val))
            // An object holding an implicit `Ordering[C]` — `C`'s companion,
            // whose `ord` is in `C`'s implicit scope — is initialized up front:
            // the sorts read the default ordering from a run-time registry its
            // initializer fills, where Scala reaches `C.ord` (and so runs the
            // initializer) through the implicit argument itself.
            .filter(|o| {
                let src = o
                    .name
                    .strip_suffix('$')
                    .filter(|c| companions.contains_key(*c));
                let prefix = format!("{}.", src.unwrap_or(&o.name));
                !prog.implicits.iter().any(|(n, t)| {
                    n.starts_with(&prefix) && crate::parser::ordering_elem(t).is_some()
                })
            })
            .map(|o| o.name.clone())
            .collect(),
        in_lambda: false,
        // Likewise for `+=`: only a program that builds a mutable collection
        // can need the run-time growable test (see `compound_tail`).
        has_mutable: program_any(prog, &classes, &objects, body_has_mutable),
        unwind: Vec::new(),
        try_counter: 0,
    };
    c.infer_results(&prog.functions, &classes, &objects);

    // Publish each declared type's supertypes + constructor arity to the runtime
    // before anything runs: `case s: Shape` and the derived `case class` members
    // both need shape the flat record cannot carry. Emitted only when the
    // program declares a supertype anywhere, so a hierarchy-free program keeps
    // the bytecode it had.
    let needs_types = classes.iter().any(|cd| {
        !cd.parents.is_empty()
            || cd.is_trait
            || cd.params.len() != cd.field_names.len()
            || cd.first_list.is_some()
    }) || objects.iter().any(|o| !o.parents.is_empty())
        || !prog.jvm_prefixes.is_empty();
    if needs_types {
        for cd in &classes {
            let meta = &c.classes[&cd.name];
            // A case class's product is its FIRST parameter list.
            let (supers, arity) = (meta.supers.join(","), cd.first_list.unwrap_or(meta.arity));
            let prefix = prog.jvm_prefixes.get(&cd.name).map_or("", String::as_str);
            c.emit_type_reg(&cd.name, &supers, arity, prefix);
        }
        for od in &objects {
            let supers = c.objects[&od.name].supers.join(",");
            let prefix = prog.jvm_prefixes.get(&od.name).map_or("", String::as_str);
            c.emit_type_reg(&od.name, &supers, 0, prefix);
        }
    }

    // Singleton-object `val`s initialize into `Name.val` globals. Scala runs an
    // object's initializer on FIRST ACCESS; an object whose body holds only
    // literal `val`s cannot tell, so it is filled here before `main`, and every
    // other one runs from its `Obj$clinit` subroutine (see `lazy_objects`).
    for od in &objects {
        if !c.lazy_objects.contains(&od.name) {
            c.object_inits(od)?;
            c.adopt_object_record(od);
        }
    }

    // An `extends App` body's `val`s are FIELDS of the entry object, and a JVM
    // field holds its type's default from the moment the object exists. A
    // forward reference therefore reads that default, not an absent value:
    // `println(later); val later: Int = 7` prints `0` in Scala, `0.0` for a
    // `Double`, `false` for a `Boolean` and `null` for a reference type.
    // Pre-storing the defaults reproduces it; the declaration that follows
    // overwrites, exactly as the object's constructor does.
    c.emit_field_defaults(&prog.main);

    // Main body runs first after the object inits (the VM starts at ip 0), so the
    // tracing JIT's early anchor still fires on real work.
    c.entry_this = prog.entry_is_object.then(|| prog.object_name.clone());
    for stmt in &prog.main {
        c.stmt(stmt)?;
    }

    // Every subroutine (free `def`s, class constructors + methods, object
    // methods, and lambda bodies) lives after `main`, jumped over on the
    // fall-through; each is reached only through its `Op::Call`/`find_sub` entry.
    // Lambdas discovered while lowering `main` mean the subs region is needed even
    // with no `def`/`class`.
    let has_subs = !prog.functions.is_empty()
        || !classes.is_empty()
        || objects.iter().any(|o| !o.methods.is_empty())
        || !c.lazy_objects.is_empty()
        || !c.pending_closures.is_empty();
    if has_subs {
        let skip = c.b.emit(Op::Jump(0), 0);
        for func in &prog.functions {
            c.entry_this = (prog.entry_is_object && !prog.top_level_defs.contains(&func.name))
                .then(|| prog.object_name.clone());
            c.function_body(func)?;
        }
        c.entry_this = None;
        for cd in &classes {
            // A trait has no constructor — only the concrete methods a mixing
            // class dispatches into.
            if !cd.is_trait {
                c.class_constructor(cd, &by_name)?;
            }
            for m in &cd.methods {
                if !m.is_abstract {
                    c.class_method(cd, m)?;
                }
            }
        }
        for od in &objects {
            if c.lazy_objects.contains(&od.name) {
                c.object_clinit(od)?;
            }
            for m in &od.methods {
                c.object_method(od, m)?;
            }
        }
        // Drain lambda bodies last; emitting one may enqueue further nested ones.
        while let Some(pc) = c.pending_closures.pop_front() {
            c.emit_closure(pc)?;
        }
        let end = c.b.current_pos();
        c.b.patch_jump(skip, end);
    }
    Ok(c.b.build())
}

/// The built-in `Some(value)` case class (`Option`'s non-empty case).
fn builtin_some() -> ClassDecl {
    builtin_case1("Some", "value")
}

/// A built-in single-field `case class` (`Some`, `Left`, `Right`).
fn builtin_case1(name: &str, field: &str) -> ClassDecl {
    ClassDecl {
        name: name.to_string(),
        is_case: true,
        is_trait: false,
        parents: Vec::new(),
        super_args: Vec::new(),
        params: vec![field.to_string()],
        param_by_name: vec![false],
        param_tys: vec![None],
        param_defaults: vec![None],
        first_list: None,
        body: Vec::new(),
        field_names: vec![field.to_string()],
        methods: Vec::new(),
        captures: Vec::new(),
    }
}

/// The built-in `None` case object (`Option`'s empty case) — a zero-field
/// singleton so two `None`s compare structurally equal.
fn builtin_none() -> ObjectDecl {
    ObjectDecl {
        name: "None".to_string(),
        is_case: true,
        parents: Vec::new(),
        body: Vec::new(),
        super_args: Vec::new(),
        methods: Vec::new(),
    }
}

/// The synthetic name of a class constructor subroutine.
/// The base-most USER class of `cd`'s superclass chain, when that class
/// extends a built-in JDK throwable (`class E(m: String) extends Exception(m)`)
/// — the one whose `extends` arguments are the throwable's constructor
/// arguments. `None` for a class that is not a throwable.
fn throwable_base<'a>(
    cd: &'a ClassDecl,
    by_name: &HashMap<&str, &'a ClassDecl>,
) -> Option<&'a ClassDecl> {
    let mut level = cd;
    // Bounded like `linearize`, so a cyclic `extends` terminates.
    for _ in 0..64 {
        let parent = level.parents.first()?;
        match by_name.get(parent.as_str()) {
            Some(p) => level = p,
            None => return crate::host::is_builtin_throwable(parent).then_some(level),
        }
    }
    None
}

fn ctor_name(class: &str) -> String {
    format!("{class}$new")
}

/// The synthetic name of a `class`/`object` method subroutine.
fn method_sub_name(owner: &str, method: &str) -> String {
    format!("{owner}${method}")
}

/// The global-variable name backing an `object`'s `val` member.
fn object_field_global(obj: &str, field: &str) -> String {
    format!("{obj}.{field}")
}

/// Whether an `object` body statement is a `val`/`var` with a LITERAL
/// initializer — the one statement whose evaluation order nothing can observe.
fn is_literal_val(s: &Stmt) -> bool {
    matches!(
        &s.kind,
        StmtKind::Local {
            init: Some(
                Expr::Int(_)
                    | Expr::Long(_)
                    | Expr::Float(_)
                    | Expr::Bool(_)
                    | Expr::Char(_)
                    | Expr::Str(_)
            ),
            is_lazy: false,
            ..
        }
    )
}

/// The default a JVM field of the declared type `ty` (or, undeclared, of the
/// literal type of `init`) holds before its initializer runs, as the op that
/// loads it and whether it is a `Char`. `None` for a reference type, whose
/// default `null` is what an unassigned global already reads as.
fn field_default(ty: Option<&str>, init: Option<&Expr>) -> Option<(Op, bool)> {
    let declared = ty.map(str::to_string).or_else(|| match init? {
        Expr::Int(_) => Some("Int".to_string()),
        Expr::Long(_) => Some("Long".to_string()),
        Expr::Float(_) => Some("Double".to_string()),
        Expr::Bool(_) => Some("Boolean".to_string()),
        Expr::Char(_) => Some("Char".to_string()),
        _ => None,
    })?;
    match declared.as_str() {
        "Int" | "Long" | "Short" | "Byte" => Some((Op::LoadInt(0), false)),
        "Double" | "Float" => Some((Op::LoadFloat(0.0), false)),
        "Boolean" => Some((Op::LoadFalse, false)),
        // `'\u0000'`, which Scala prints as the NUL character itself.
        "Char" => Some((Op::LoadInt(0), true)),
        _ => None,
    }
}

impl Compiler {
    /// Compile one statement, then — in a program that contains a `try` — the
    /// unwind check that carries an in-flight exception outward.
    ///
    /// The check lives at the statement boundary, which is the only point where
    /// the operand stack is guaranteed balanced, so jumping away from it cannot
    /// strand a partial value.
    fn stmt(&mut self, s: &Stmt) -> Result<(), String> {
        self.stmt_inner(s)?;
        self.unwind_check();
        Ok(())
    }

    /// Emit the post-statement `EXC_PENDING` test and the jump the innermost
    /// enclosing construct wants for it. A no-op unless the program has a `try`.
    fn unwind_check(&mut self) {
        self.unwind_check_dropping(0);
    }

    /// [`unwind_check`](Self::unwind_check) at a point where `drop` values are
    /// sitting on the operand stack: they are popped on the unwind path so the
    /// jump leaves the stack balanced.
    ///
    /// The `drop == 1` form guards a *binding store*. Without it, a raise while
    /// computing an initializer would still commit the resulting garbage to the
    /// `val`/`var` before control reached the handler, and a handler that reads
    /// that binding would see `null` instead of its previous value — visible in
    /// `try { acc += 10 / 0 } catch { case _ => acc += 100 }`.
    fn unwind_check_dropping(&mut self, drop: usize) {
        if !self.has_try {
            return;
        }
        self.b.emit(Op::CallBuiltin(crate::host::EXC_PENDING, 0), 0);
        let j_ok = self.b.emit(Op::JumpIfFalse(0), 0);
        for _ in 0..drop {
            self.b.emit(Op::Pop, 0);
        }
        match self.unwind.last().map(|f| f.kind) {
            // A `try` body or a loop body: jump forward to the construct's
            // exception exit, patched by whoever pushed the frame.
            Some(UnwindKind::Try) | Some(UnwindKind::Loop) => {
                let j = self.b.emit(Op::Jump(0), 0);
                self.unwind
                    .last_mut()
                    .expect("just matched a frame")
                    .jumps
                    .push(j);
            }
            // A `def`/method body: the frame a non-local return targets. Take
            // the parked return value and answer it; a real exception makes
            // `NLR_TAKE` answer `Unit` and stays in flight, so the caller's own
            // check resumes the walk in its frame. `ReturnValue` (not the bare
            // `Return` the Unit tail paths use) so the call site still receives
            // exactly one value whatever position it is in.
            Some(UnwindKind::Def) => {
                self.b.emit(Op::CallBuiltin(crate::host::NLR_TAKE, 0), 0);
                self.b.emit(Op::ReturnValue, 0);
            }
            // A lambda body: pass everything through, non-local return included.
            Some(UnwindKind::Lambda) => {
                self.emit_unit(0);
                self.b.emit(Op::ReturnValue, 0);
            }
            // Top level: nothing left to unwind into, so the exception is
            // uncaught and stops the run.
            None => {
                self.b.emit(Op::CallBuiltin(crate::host::EXC_ABORT, 0), 0);
                self.b.emit(Op::Pop, 0);
            }
        }
        let at = self.b.current_pos();
        self.b.patch_jump(j_ok, at);
    }

    /// Push an unwind frame for a construct that catches the walk (`try` body,
    /// loop body, function body).
    fn push_unwind(&mut self, kind: UnwindKind) {
        self.unwind.push(UnwindFrame {
            kind,
            jumps: Vec::new(),
        });
    }

    /// Pop the innermost unwind frame and patch its collected jumps to `target`.
    fn pop_unwind_to(&mut self, target: usize) {
        if let Some(f) = self.unwind.pop() {
            for j in f.jumps {
                self.b.patch_jump(j, target);
            }
        }
    }

    fn stmt_inner(&mut self, s: &Stmt) -> Result<(), String> {
        if self.debug && s.line != 0 {
            self.b
                .emit(Op::CallBuiltin(crate::host::DBG_LINE, 0), s.line);
            self.b.emit(Op::Pop, s.line);
        }
        match &s.kind {
            StmtKind::Local {
                name,
                init,
                is_val,
                is_lazy,
                ty,
            } => {
                let place = self.declare_place(name);
                self.vals.insert(name.clone(), *is_val);
                // The binding's numeric width: the declared type when there is
                // one (`val n: Long = 1`), otherwise inferred from the
                // initializer, which is how Scala itself types a bare `val`.
                let w = self.binding_width(ty.as_deref(), init.as_ref());
                self.widths.insert(name.clone(), w);
                // A `var` a closure assigns lives in a heap cell, allocated here
                // even without an initializer so the closure has something to
                // write through (see [`boxed_vars`]).
                // The initializer is converted to the DECLARED type, which
                // between the two floating widths is a real conversion: `val x:
                // Float = 1` stores `1.0f`, and `val d: Double = 0.1f` stores
                // `0.10000000149011612`. A value that already has the declared
                // width needs nothing.
                // Emitted whenever the annotation names a floating width. Both
                // builtins pass through a value that already has it, so the
                // only cost of not narrowing the test further is one op on a
                // declaration that did not need one.
                let conv = declared_conv(ty.as_deref());
                // An implicit conversion, when the initializer needs one to
                // reach the declared type. Rewritten before lowering, so what
                // is compiled is an ordinary call.
                let converted_init = init.as_ref().and_then(|e| self.converted(e, ty.as_deref()));
                let init = &match (converted_init, ty) {
                    (Some(c), _) => Some(c),
                    (None, Some(_)) => init.as_ref().map(|e| typed_literal(e, ty.as_deref())),
                    (None, None) => init
                        .as_ref()
                        .map(|e| self.harmonized(e).unwrap_or_else(|| e.clone())),
                };
                // `lazy val x = e` — the initializer becomes a zero-argument
                // thunk parked in a cell, and every read of `x` forces it once
                // (see [`crate::host::LAZY_FORCE`]). The cell is what gives the
                // memoization somewhere to write the forced value back to, so a
                // lazy binding is always boxed whether or not a closure
                // captures it.
                if *is_lazy {
                    self.lazies.insert(name.clone());
                    // The cell is stored BEFORE the thunk is built, because the
                    // thunk may name the binding itself: `lazy val fib:
                    // LazyList[Int] = 0 #:: 1 #:: fib.zip(fib.tail)…` inside a
                    // `def`. A closure captures the cell handle by value, so
                    // building it first captured the still-empty slot and the
                    // forced tail read `null` (`value is not a LazyList`).
                    self.b.emit(Op::LoadUndef, 0);
                    self.b.emit(Op::CallBuiltin(crate::host::CELL_NEW, 1), 0);
                    self.emit_store(place);
                    if let Some(e) = init {
                        self.lambda(&[], e, false)?;
                        self.b
                            .emit(Op::CallBuiltin(crate::host::LAZY_NEW, 1), s.line);
                        self.unwind_check_dropping(1);
                        self.emit_load(place);
                        self.b.emit(Op::CallBuiltin(crate::host::CELL_SET, 2), 0);
                        self.b.emit(Op::Pop, 0);
                    }
                    return Ok(());
                }
                if self.is_boxed(name) {
                    match init {
                        Some(e) => self.expr(e)?,
                        None => {
                            self.b.emit(Op::LoadUndef, 0);
                        }
                    }
                    if let (Some(c), true) = (conv.as_ref(), init.is_some()) {
                        self.emit_conv(c, s.line);
                    }
                    if init.is_some() {
                        self.emit_ordering_registration(name, ty.as_deref(), s.line);
                    }
                    self.unwind_check_dropping(1);
                    self.b.emit(Op::CallBuiltin(crate::host::CELL_NEW, 1), 0);
                    self.emit_store(place);
                    return Ok(());
                }
                if let Some(e) = init {
                    self.expr(e)?;
                    if let Some(c) = &conv {
                        self.emit_conv(c, s.line);
                    }
                    self.emit_ordering_registration(name, ty.as_deref(), s.line);
                    self.unwind_check_dropping(1);
                    self.emit_store(place);
                }
                // An initializer-less binding is unbound until first assigned
                // (Scala requires an initializer for concrete `val`/`var`; slice
                // 1 does not enforce it).
                Ok(())
            }
            // `val (a, b) = pair` — a pattern definition. The initializer is
            // evaluated once into an anonymous place, the pattern binds against
            // it into the ENCLOSING scope, and a mismatch raises the same
            // `scala.MatchError` a failed `match` does.
            StmtKind::Destructure { pat, init } => {
                self.expr(init)?;
                self.unwind_check_dropping(1);
                self.obj_counter += 1;
                let src = self.declare_place(&format!(" destr_{}", self.obj_counter));
                self.emit_store(src);
                let mut fail_jumps = Vec::new();
                let shape = self.shape(init);
                self.bind_shapes(pat, shape.as_deref());
                self.match_pattern(pat, src, &mut fail_jumps)?;
                let ok = self.b.emit(Op::Jump(0), 0);
                let at = self.b.current_pos();
                for j in fail_jumps {
                    self.b.patch_jump(j, at);
                }
                self.emit_load(src);
                self.b.emit(Op::CallBuiltin(crate::host::SMATCHERR, 1), 0);
                self.b.emit(Op::Pop, 0);
                let end = self.b.current_pos();
                self.b.patch_jump(ok, end);
                Ok(())
            }
            StmtKind::PlaceAssign { place, op, value } => {
                self.place_assign(place, *op, value, s.line)
            }
            StmtKind::Assign { name, op, value } => self.name_assign(name, *op, value, s.line),
            StmtKind::Return(val) => {
                // A `return` that has to leave a lambda frame, or run an
                // enclosing `finally` on its way out, is lowered the way Scala
                // lowers it: park the value as a non-local return and let the
                // unwind walk carry it (through every `finally`) to the method
                // frame, whose check answers it. Everything else is the direct,
                // free form — pop the frame with the value on the stack.
                if self.in_lambda || self.unwind.iter().any(|f| f.kind == UnwindKind::Try) {
                    match val {
                        Some(e) => {
                            self.expr(e)?;
                            // Out of a `try` in the def itself, the declared
                            // return type is this body's; out of a lambda it
                            // is not known here, and the value goes as is.
                            if !self.in_lambda {
                                self.emit_ret_conv(s.line);
                            }
                        }
                        None => {
                            self.emit_unit(s.line);
                        }
                    };
                    self.b
                        .emit(Op::CallBuiltin(crate::host::NLR_RAISE, 1), s.line);
                    self.b.emit(Op::Pop, s.line);
                    return Ok(());
                }
                // `return e` / bare `return` — leave the enclosing `def` (frame
                // popped by `ReturnValue`/`Return`). At the top level (frame 0)
                // the VM treats it as program end.
                match val {
                    Some(e) => {
                        self.expr(e)?;
                        self.emit_ret_conv(s.line);
                        self.b.emit(Op::ReturnValue, s.line);
                    }
                    None => {
                        self.emit_return_unit(s.line);
                    }
                }
                Ok(())
            }
            StmtKind::Expr(Expr::Println { newline, arg }) => {
                // The print builtin returns `Unit`; discard it in statement
                // position.
                self.println(*newline, arg.as_deref())?;
                self.b.emit(Op::Pop, 0);
                Ok(())
            }
            StmtKind::Expr(e) => {
                self.expr(e)?;
                self.b.emit(Op::Pop, 0);
                Ok(())
            }
            StmtKind::If { cond, then, els } => self.if_stmt(cond, then, els),
            StmtKind::While { cond, body } => self.while_stmt(cond, body),
            // `crate::resolve` hoists every block-local `def` into
            // `Program::functions` and deletes the statement, so one surviving
            // here means that pass was skipped.
            StmtKind::DefDecl(f) => Err(format!(
                "scalars: internal: unresolved local def `{}`",
                f.name
            )),
            StmtKind::TypeDecl(names) => Err(format!(
                "scalars: internal: unscoped local type `{}`",
                names.join("`, `")
            )),
        }
    }

    fn if_stmt(&mut self, cond: &Expr, then: &[Stmt], els: &[Stmt]) -> Result<(), String> {
        self.expr(cond)?;
        let jf = self.b.emit(Op::JumpIfFalse(0), 0);
        for s in then {
            self.stmt(s)?;
        }
        if els.is_empty() {
            let end = self.b.current_pos();
            self.b.patch_jump(jf, end);
        } else {
            let jend = self.b.emit(Op::Jump(0), 0);
            let else_start = self.b.current_pos();
            self.b.patch_jump(jf, else_start);
            for s in els {
                self.stmt(s)?;
            }
            let end = self.b.current_pos();
            self.b.patch_jump(jend, end);
        }
        Ok(())
    }

    /// Lower `while (cond) { … }` **rotated**: the body comes first and the test
    /// sits at the BOTTOM, reached on entry by one forward jump, so the loop
    /// closes with a *conditional* backward branch (`JumpIfTrue`) rather than an
    /// unconditional `Jump` back to a test at the top.
    ///
    /// That shape is what fusevm's tracing JIT requires — it closes a recorded
    /// trace only on a conditional backward branch. Emitted the other way,
    /// `--tiers` reported `trace-eligible=false traced=false` for every `while`
    /// and every `for` this frontend produced, and a hot loop stayed in the
    /// interpreter however many times it ran.
    ///
    /// The test is emitted ONCE, not duplicated at the top: a Scala `while`
    /// condition may have side effects (`while ({ i += 1; i < n })`), and one
    /// copy keeps the effect at one program point as well as keeping the
    /// bytecode the same size. Evaluation count is unchanged either way — a
    /// top-test loop evaluates the condition `n + 1` times for `n` iterations,
    /// and so does this: once on the way in through the forward jump, then once
    /// after each body run.
    fn while_stmt(&mut self, cond: &Expr, body: &[Stmt]) -> Result<(), String> {
        let to_test = self.b.emit(Op::Jump(0), 0);
        let top = self.b.current_pos();
        // A raise inside the body must leave the loop instead of spinning on
        // garbage; the check after the whole `while` statement continues outward.
        self.push_unwind(UnwindKind::Loop);
        for s in body {
            self.stmt(s)?;
        }
        let test = self.b.current_pos();
        self.b.patch_jump(to_test, test);
        self.expr(cond)?;
        self.b.emit(Op::JumpIfTrue(top), 0);
        let end = self.b.current_pos();
        // An unwinding body jumps here, PAST the bottom test — a raise must not
        // evaluate the condition one more time on its way out.
        self.pop_unwind_to(end);
        Ok(())
    }

    /// Lower a `for` comprehension. `yield_into` carries the `(result-array,
    /// length-counter)` places for a `yield` (append each body value); it is
    /// `None` for a side-effecting `foreach`. Enumerators are lowered
    /// left-to-right by `idx`: a generator emits a counted loop whose body
    /// recurses into the next enumerator; a guard emits a conditional around the
    /// recursion (`withFilter`). The range's upper bound is snapshotted into a
    /// synthetic local (Scala evaluates the range once).
    fn lower_for(
        &mut self,
        enums: &[ForEnum],
        idx: usize,
        body: &Expr,
        yield_into: Option<(Place, Place)>,
    ) -> Result<(), String> {
        if idx == enums.len() {
            // Innermost: evaluate the body per binding.
            match yield_into {
                Some((arr, len)) => {
                    // result(len) = body; len += 1
                    self.expr(body)?;
                    self.emit_load(len);
                    self.emit_array_set(arr);
                    self.emit_load(len);
                    self.b.emit(Op::LoadInt(1), 0);
                    self.b.emit(Op::Add, 0);
                    self.emit_store(len);
                }
                // foreach: run for effect, discard the value.
                //
                // A braced body is lowered STATEMENT by statement rather than as
                // an expression whose value is popped. The two run the same code
                // except at the end: a block whose last statement is not an
                // expression has no value, so `block_expr` synthesizes a `Unit`
                // — `CallBuiltin(MAKE_TUPLE, 0)` — purely for this `Pop` to drop
                // again. That pair is not free. fusevm's tracing JIT refuses to
                // record through a `CallBuiltin`, so the one dead op sat in
                // every `for (i <- a until b) { … }` body and kept the loop out
                // of the JIT however hot it got.
                None => match body {
                    Expr::Block(stmts) => {
                        for s in stmts {
                            self.stmt(s)?;
                        }
                    }
                    _ => {
                        self.expr(body)?;
                        self.b.emit(Op::Pop, 0);
                    }
                },
            }
            return Ok(());
        }
        match &enums[idx] {
            // Collection generators are desugared to `.map`/`.flatMap` before
            // `lower_for` (the counted-loop path handles integer ranges only).
            ForEnum::GenColl { .. } => {
                unreachable!("collection generators are desugared before lower_for")
            }
            ForEnum::ValPat { .. } => {
                unreachable!("a pattern definition forces the desugared form")
            }
            ForEnum::Guard(cond) => {
                self.expr(cond)?;
                let jf = self.b.emit(Op::JumpIfFalse(0), 0);
                self.lower_for(enums, idx + 1, body, yield_into)?;
                let end = self.b.current_pos();
                self.b.patch_jump(jf, end);
            }
            // `y = e` inside a counted loop: re-evaluate `e` per iteration into
            // its own slot, in scope for the enumerators to the right and the
            // body. No closure is built, so the loop stays trace-eligible.
            ForEnum::Val { name, value } => {
                self.expr(value)?;
                if self.is_boxed(name) {
                    self.b.emit(Op::CallBuiltin(crate::host::CELL_NEW, 1), 0);
                }
                let place = self.declare_place(name);
                self.emit_store(place);
                self.lower_for(enums, idx + 1, body, yield_into)?;
            }
            ForEnum::Gen {
                name,
                start,
                end,
                inclusive,
                step,
            } => {
                Self::reject_char_range(start, end)?;
                self.expr(start)?;
                // The counter is a raw slot the loop increments in place. When
                // the frame keeps a `var` of the same name in a heap cell (see
                // [`boxed_vars`]), every read of the name goes through the cell,
                // so the counter moves to a hidden slot and each iteration binds
                // the name to a fresh cell holding it.
                let boxed_name = self.is_boxed(name).then(|| self.declare_place(name));
                let vplace = match boxed_name {
                    Some(_) => {
                        self.for_counter += 1;
                        self.declare_place(&format!(" for_ctr_{}", self.for_counter))
                    }
                    None => self.declare_place(name),
                };
                self.emit_store(vplace);
                self.for_counter += 1;
                let bound = format!(" for_end_{}", self.for_counter);
                self.expr(end)?;
                let bplace = self.declare_place(&bound);
                self.emit_store(bplace);
                // The step is snapshotted alongside the bound: Scala evaluates
                // the whole `a until b by s` range object once, before iterating.
                // `None` (no `by`) keeps the historical `LoadInt(1)` increment so
                // step-less loops emit byte-identical code to before.
                let splace = match step {
                    Some(s) => {
                        self.for_counter += 1;
                        let sname = format!(" for_step_{}", self.for_counter);
                        self.expr(s)?;
                        let p = self.declare_place(&sname);
                        self.emit_store(p);
                        Some(p)
                    }
                    None => None,
                };
                // A zero step has no direction and would spin forever, so guard
                // it exactly as Scala's `Range` does. Skipped when the step is a
                // literal known non-zero (the usual case), so `by 2` costs
                // nothing.
                let j_zero = match splace {
                    Some(sp) if const_step(step.as_ref()).is_none() => {
                        self.emit_load(sp);
                        self.b.emit(Op::LoadInt(0), 0);
                        self.b.emit(Op::NumEq, 0);
                        let j_ok = self.b.emit(Op::JumpIfFalse(0), 0);
                        self.emit_throwable(
                            "java.lang.IllegalArgumentException",
                            "step cannot be 0.",
                        );
                        let j = self.b.emit(Op::Jump(0), 0);
                        let ok = self.b.current_pos();
                        self.b.patch_jump(j_ok, ok);
                        Some(j)
                    }
                    _ => None,
                };
                // Rotated, for the reason [`Compiler::while_stmt`] gives: the
                // bound test sits at the BOTTOM and closes the loop with a
                // conditional backward branch, which is the only shape fusevm's
                // tracing JIT compiles. The test is reached on entry by this one
                // forward jump, so a zero-iteration range still runs it first.
                let to_test = self.b.emit(Op::Jump(0), 0);
                let top = self.b.current_pos();
                // As in `while_stmt`: a raise in the body exits the loop rather
                // than iterating on garbage.
                self.push_unwind(UnwindKind::Loop);
                if let Some(named) = boxed_name {
                    self.emit_load(vplace);
                    self.b.emit(Op::CallBuiltin(crate::host::CELL_NEW, 1), 0);
                    self.emit_store(named);
                }
                self.lower_for(enums, idx + 1, body, yield_into)?;
                // The innermost `lower_for` ends in an *expression* (the body
                // value), not a statement, so nothing above emitted a check for
                // it; without this one a raise in a single-expression body would
                // spin the loop forever.
                self.unwind_check();
                self.emit_load(vplace);
                match splace {
                    Some(sp) => self.emit_load(sp),
                    None => {
                        self.b.emit(Op::LoadInt(1), 0);
                    }
                }
                self.b.emit(Op::Add, 0);
                self.emit_store(vplace);
                let test = self.b.current_pos();
                self.b.patch_jump(to_test, test);
                match (splace, const_step(step.as_ref())) {
                    // No `by`, or a literal `by` whose sign is known at compile
                    // time: one static bound test, exactly as before.
                    (None, _) | (Some(_), Some(_)) => {
                        let descending = const_step(step.as_ref()).is_some_and(|n| n < 0);
                        self.emit_load(vplace);
                        self.emit_load(bplace);
                        self.b.emit(range_test(*inclusive, descending), 0);
                    }
                    // A non-literal `by`: the direction is only known at runtime,
                    // so branch on `step > 0` and pick the matching bound test.
                    (Some(sp), None) => {
                        self.emit_load(sp);
                        self.b.emit(Op::LoadInt(0), 0);
                        self.b.emit(Op::NumGt, 0);
                        let j_desc = self.b.emit(Op::JumpIfFalse(0), 0);
                        self.emit_load(vplace);
                        self.emit_load(bplace);
                        self.b.emit(range_test(*inclusive, false), 0);
                        let j_done = self.b.emit(Op::Jump(0), 0);
                        let desc_at = self.b.current_pos();
                        self.b.patch_jump(j_desc, desc_at);
                        self.emit_load(vplace);
                        self.emit_load(bplace);
                        self.b.emit(range_test(*inclusive, true), 0);
                        let done_at = self.b.current_pos();
                        self.b.patch_jump(j_done, done_at);
                    }
                }
                self.b.emit(Op::JumpIfTrue(top), 0);
                let end_pos = self.b.current_pos();
                self.pop_unwind_to(end_pos);
                if let Some(j) = j_zero {
                    self.b.patch_jump(j, end_pos);
                }
            }
        }
        Ok(())
    }

    /// Emit an array element-set for `place` — `[value, index]` on the stack,
    /// growing the array to fit (frame slot inside a `def`, global at top level).
    fn emit_array_set(&mut self, p: Place) {
        match p {
            Place::Slot(s) => self.b.emit(Op::SlotArraySet(s), 0),
            Place::Global(i) => self.b.emit(Op::ArraySet(i), 0),
        };
    }

    /// Lower `println(arg)` / `print(arg)` to the Scala-formatting print builtin.
    /// Leaves the builtin's `Unit` return value on the stack.
    fn println(&mut self, newline: bool, arg: Option<&Expr>) -> Result<(), String> {
        let n = match arg {
            Some(e) => {
                self.expr(e)?;
                // `println(0.1f)` prints `0.1`; the `Double` holding those bits
                // prints `0.10000000149011612`. Rendering here rather than in
                // the print builtin is what lets the one value model carry both
                // — only the compiler knows which type this expression had.
                self.emit_f32_str(self.num_ty(e), 0);
                1
            }
            None => 0,
        };
        let id = if newline {
            crate::host::SPRINTLN
        } else {
            crate::host::SPRINT
        };
        self.b.emit(Op::CallBuiltin(id, n), 0);
        Ok(())
    }

    fn expr(&mut self, e: &Expr) -> Result<(), String> {
        match e {
            // A `Long` literal loads exactly as an `Int` one does — the value
            // model is the same `i64`. Only the STATIC width differs, and that is
            // read off the AST node by `num_ty`, never off the emitted constant.
            Expr::Int(n) | Expr::Long(n) => {
                self.b.emit(Op::LoadInt(*n), 0);
            }
            Expr::Float(f) => {
                let c = self.b.add_constant(Value::float(*f));
                self.b.emit(Op::LoadConst(c), 0);
            }
            // A `Float` literal loads a `Float` CONSTANT — a distinct runtime
            // value carrying its own width (see `scala.Float` in
            // [`crate::host`]), not the `Double` holding the same bits. The
            // lexer already rounded it to 32-bit precision.
            Expr::Float32(f) => {
                let c = self.b.add_constant(crate::host::make_f32(*f as f32));
                self.b.emit(Op::LoadConst(c), 0);
            }
            Expr::Str(s) => {
                let c = self.b.add_constant(Value::str(s.clone()));
                self.b.emit(Op::LoadConst(c), 0);
            }
            // A `Char` is a host-interned value, so the literal loads its code
            // point and lets `CHAR_NEW` hand back the shared handle.
            Expr::Char(c) => {
                self.b.emit(Op::LoadInt(*c as u32 as i64), 0);
                self.b.emit(Op::CallBuiltin(crate::host::CHAR_NEW, 1), 0);
            }
            Expr::Bool(b) => {
                self.b
                    .emit(if *b { Op::LoadTrue } else { Op::LoadFalse }, 0);
            }
            Expr::Null => {
                let c = self.b.add_constant(Value::Undef);
                self.b.emit(Op::LoadConst(c), 0);
            }
            Expr::Var(name) => self.var_ref(name)?,
            // The `@main` parameter binding: index and declared type go to the
            // host reader, which either answers the converted value or ends the
            // run the way `CommandLineParser.showError` does.
            Expr::MainArg { index, ty, rest } => {
                self.b.emit(Op::LoadInt(*index as i64), 0);
                let c = self.b.add_constant(Value::str(ty.clone()));
                self.b.emit(Op::LoadConst(c), 0);
                let reader = if *rest {
                    crate::host::MAIN_REST
                } else {
                    crate::host::MAIN_ARG
                };
                self.b.emit(Op::CallBuiltin(reader, 2), 0);
            }
            Expr::MainArgv => {
                self.b.emit(Op::CallBuiltin(crate::host::MAIN_ARGV, 0), 0);
            }
            // `adapt_args` strips these off a `def` call; reaching the general
            // lowering means the callee has no named parameter list to match.
            Expr::NamedArg { name, .. } => {
                return Err(format!(
                    "scalars: named argument `{name} = …` is only supported on a `def` call"
                ))
            }
            Expr::Unary { op, rhs } if self.user_unary(*op, rhs)? => {}
            Expr::Unary { op, rhs } => {
                let w = self.num_ty(rhs);
                self.expr(rhs)?;
                match op {
                    UnOp::Neg => {
                        self.b.emit(Op::Negate, 0);
                        // `-Int.MinValue` is `Int.MinValue` — negation is the
                        // one unary operator that can overflow.
                        self.narrow(w, 0);
                    }
                    UnOp::Not => {
                        self.b.emit(Op::LogNot, 0);
                    }
                    // `~x` is `x.unary_~`, dispatched through the host so it
                    // reports the Scala message on a non-integral receiver.
                    UnOp::Complement => {
                        let nc = self.b.add_constant(Value::str("unary_~".to_string()));
                        self.b.emit(Op::LoadConst(nc), 0);
                        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
                    }
                }
            }
            Expr::Binary { op, lhs, rhs } => self.binary(*op, lhs, rhs)?,
            // Println in value position: the print builtin already leaves its
            // `Unit` return value on the stack.
            Expr::Println { newline, arg } => {
                self.println(*newline, arg.as_deref())?;
            }
            Expr::Call { name, args, line } => {
                let harmonized = match args.as_slice() {
                    [arg] if is_wrapper(name) => self.harmonized(arg).map(|a| vec![a]),
                    _ => None,
                };
                self.call(name, harmonized.as_ref().unwrap_or(args), *line)?
            }
            Expr::Method {
                recv,
                name,
                args,
                line,
            } => {
                let harmonized = self.harmonized(recv);
                self.method(harmonized.as_ref().unwrap_or(recv), name, args, *line)?
            }
            Expr::CompoundAssign {
                target,
                op,
                value,
                line,
            } => self.compound_assign_expr(target, *op, value, *line)?,
            Expr::New { name, args, line } => self.construct(name, args, *line)?,
            Expr::Copy {
                recv,
                updates,
                line,
            } => self.copy_expr(recv, updates, *line)?,
            Expr::If { cond, then, els } => self.if_expr(cond, then, els.as_deref())?,
            Expr::Block(stmts) => self.block_expr(stmts)?,
            Expr::Match { scrut, arms } => self.match_expr(scrut, arms)?,
            Expr::Try {
                body,
                catches,
                finalizer,
            } => self.try_expr(body, catches, finalizer.as_deref())?,
            Expr::Throw { value, line } => {
                self.expr(value)?;
                self.b
                    .emit(Op::CallBuiltin(crate::host::EXC_THROW, 1), *line);
            }
            Expr::Format { value, spec, line } => {
                self.expr(value)?;
                // `%s` of a `Float` is its `Float.toString`, so it renders here
                // like any other crossing into a `String`. The NUMERIC
                // conversions must NOT: Scala widens a `Float` argument to a
                // `Double` for them, which is why `f"${1.0f/3.0f}%.9f"` is
                // `0.333333343` — nine digits the single-precision decimal does
                // not have.
                if spec.ends_with('s') {
                    self.emit_f32_str(self.num_ty(value), *line);
                }
                let c = self.b.add_constant(Value::str(spec.clone()));
                self.b.emit(Op::LoadConst(c), *line);
                // The splice's static integral type, when it is not `Int`:
                // `f"$b%x"` of a `Byte` renders 8 bits, of a `Long` 64.
                match self.int_box(value) {
                    Some(bx) => {
                        let k = self.b.add_constant(Value::str(bx.code().to_string()));
                        self.b.emit(Op::LoadConst(k), *line);
                        self.b.emit(Op::CallBuiltin(crate::host::SFORMAT, 3), *line);
                    }
                    None => {
                        self.b.emit(Op::CallBuiltin(crate::host::SFORMAT, 2), *line);
                    }
                }
            }
            Expr::ForYield { enums, body } => {
                // A collection generator (`x <- List(…)`) desugars to a
                // `.map`/`.flatMap`/`.withFilter` chain; a pure integer-range
                // comprehension keeps the counted-loop lowering (JIT-friendly).
                if enums.iter().any(is_coll_gen) {
                    let d = desugar_for(enums, body, true);
                    self.expr(&d)?;
                } else {
                    // result = empty Vector; len = 0
                    self.b.emit(Op::MakeArray(0), 0);
                    self.yield_counter += 1;
                    let arr = self.declare_place(&format!(" yield_{}", self.yield_counter));
                    self.emit_store(arr);
                    let len = self.declare_place(&format!(" yield_len_{}", self.yield_counter));
                    self.b.emit(Op::LoadInt(0), 0);
                    self.emit_store(len);
                    self.lower_for(enums, 0, body, Some((arr, len)))?;
                    // The comprehension's value is the accumulated Vector.
                    self.emit_load(arr);
                }
            }
            Expr::ForEach { enums, body } => {
                if enums.iter().any(is_coll_gen) {
                    let d = desugar_for(enums, body, false);
                    self.expr(&d)?;
                } else {
                    self.lower_for(enums, 0, body, None)?;
                    // `foreach` yields `Unit`.
                    self.emit_unit(0);
                }
            }
            Expr::Lambda {
                params,
                body,
                partial,
            } => self.lambda(params, body, *partial)?,
            Expr::Placeholder => {
                return Err("scalars: `_` placeholder outside an argument".to_string())
            }
            Expr::Tuple(elems) => {
                for el in elems {
                    self.open_expr(el)?;
                }
                self.b.emit(
                    Op::CallBuiltin(crate::host::MAKE_TUPLE, elems.len() as u8),
                    0,
                );
            }
            Expr::Collection { ctor, elems, .. } if ctor == REF_CAPTURE => {
                self.ref_capture(elems)?
            }
            Expr::Collection { ctor, elems, targs } => {
                let harmonized = match targs.is_empty() {
                    true => self.harmonized_elements(elems),
                    false => None,
                };
                self.collection(ctor, harmonized.as_deref().unwrap_or(elems))?
            }
        }
        Ok(())
    }

    /// `$ref(n)` — the by-reference capture argument of a lifted local `def`
    /// (see [`ParamSig::by_ref`]): `n`'s heap cell itself, which the boxing
    /// scan has given every binding passed this way.
    fn ref_capture(&mut self, elems: &[Expr]) -> Result<(), String> {
        let [Expr::Var(name)] = elems else {
            return Err("scalars: malformed by-reference capture".to_string());
        };
        if !self.is_boxed(name) {
            // The scan missed the write (a parameter DEFAULT spliced in here
            // calls the assigning `def`, and defaults are not part of the body
            // it walks). A copy would lose the write, so refuse instead.
            return Err(format!(
                "scalars: a local `def` assigns to `{name}` from a position this frontend \
                 cannot pass it by reference (a captured binding is read-only here)"
            ));
        }
        let place = self.resolve_place(name);
        self.emit_load(place);
        Ok(())
    }

    /// Lower a `List`/`Seq`/`Vector`/`Set`/`Map`/`Array` literal to its host
    /// constructor builtin.
    fn collection(&mut self, ctor: &str, elems: &[Expr]) -> Result<(), String> {
        // A user type of the same name SHADOWS the built-in collection: the
        // parser recognizes these constructors by name alone, so a program that
        // declares its own `class Stack` / `case class Queue` must construct
        // that rather than silently build the library one.
        if self.classes.contains_key(ctor) || self.objects.contains_key(ctor) {
            return self.construct(ctor, elems, 0);
        }
        if ctor == PACKED {
            return self.expr(&elems[0]);
        }
        // A spread that no repeated parameter consumed. Scala rejects `: _*`
        // anywhere but a varargs argument position, and so does this.
        if ctor == crate::parser::SPREAD {
            return Err(
                "scalars: a `: _*` argument is only allowed for a repeated parameter".to_string(),
            );
        }
        // Every collection factory IS varargs, so `List(xs: _*)` is legal — but
        // the element count is only known at run time, so it goes through
        // [`crate::host::FROM_SEQ`] instead of the fixed-`argc` `MAKE_*`
        // builtin.
        if let Some(src) = spread_operand(elems) {
            self.expr(&src)?;
            let cc = self.b.add_constant(Value::str(ctor));
            self.b.emit(Op::LoadConst(cc), 0);
            self.b.emit(Op::CallBuiltin(crate::host::FROM_SEQ, 2), 0);
            return Ok(());
        }
        for el in elems {
            self.expr(el)?;
        }
        let id = match ctor {
            // Scala 3 `Seq` and `Iterable` are `List`; `IndexedSeq` is `Vector`.
            "List" | "Seq" | "Iterable" => crate::host::MAKE_LIST,
            "Vector" | "IndexedSeq" => crate::host::MAKE_VECTOR,
            "Iterator" => crate::host::MAKE_ITERATOR,
            // Only produced by the varargs collection in `adapt_args`.
            "ArraySeq" => crate::host::MAKE_ARRAYSEQ,
            "Set" => crate::host::MAKE_SET,
            "Map" => crate::host::MAKE_MAP,
            "Array" => crate::host::MAKE_ARRAY,
            "ListBuffer" => crate::host::MAKE_LISTBUFFER,
            "ArrayBuffer" => crate::host::MAKE_ARRAYBUFFER,
            "mutable.Set" => crate::host::MAKE_MUTSET,
            "mutable.Map" => crate::host::MAKE_MUTMAP,
            "Queue" => crate::host::MAKE_QUEUE,
            "immutable.Queue" => crate::host::MAKE_IMMQUEUE,
            "PriorityQueue" => crate::host::MAKE_PRIORITYQUEUE,
            "Stack" => crate::host::MAKE_STACK,
            "ArrayDeque" => crate::host::MAKE_ARRAYDEQUE,
            "StringBuilder" => crate::host::MAKE_STRINGBUILDER,
            "LinkedHashSet" => crate::host::MAKE_LINKEDSET,
            "LinkedHashMap" => crate::host::MAKE_LINKEDMAP,
            "TreeSet" => crate::host::MAKE_SORTEDSET,
            "TreeMap" => crate::host::MAKE_SORTEDMAP,
            "ListMap" => crate::host::MAKE_LISTMAP,
            "mutable.TreeSet" => crate::host::MAKE_MUTSORTEDSET,
            "mutable.TreeMap" => crate::host::MAKE_MUTSORTEDMAP,
            "mutable.BitSet" => crate::host::MAKE_BITSET,
            _ => return Err(format!("scalars: unknown collection constructor `{ctor}`")),
        };
        self.b.emit(Op::CallBuiltin(id, elems.len() as u8), 0);
        Ok(())
    }

    /// Lower a lambda literal: queue its body for emission as a subroutine region
    /// and, at the literal site, build the runtime closure handle. Free names that
    /// resolve to an enclosing frame slot are captured by value (upvalues); free
    /// names that are globals/`def`s stay unbound and resolve at call time.
    fn lambda(&mut self, params: &[String], body: &Expr, partial: bool) -> Result<(), String> {
        // Upvalues: free names bound to an enclosing frame slot. At top level
        // (`scope` is `None`) a lambda's free names are mostly the
        // program-global bindings, read live when the closure runs.
        // The exception is a binding the entry body re-declares on every pass
        // of a loop (see [`entry_value_captures`]): Scala gives each pass its
        // own `val`, so the closure keeps the value it saw, not the last one.
        let mut captures: Vec<String> = match self.scope.as_ref() {
            Some(scope) => free_vars(params, body)
                .into_iter()
                .filter(|n| scope.slots.contains_key(n))
                .collect(),
            None => free_vars(params, body)
                .into_iter()
                .filter(|n| self.entry_value_captures.contains(n) && !self.lazies.contains(n))
                .collect(),
        };
        // A lambda inside a class method that reads a field or calls a sibling
        // method needs the enclosing `this` (slot 0) as an upvalue — as does a
        // bare `getClass`/`toString`/`hashCode`, which are `this.`'s members of
        // `Any` (`xs.map(_ => getClass.getName)` names the class).
        if let Some((cname, fields)) = self.current_class.clone() {
            let uses_this = free_vars(params, body).iter().any(|n| {
                fields.contains(n)
                    || self.class_defines_method(&cname, n)
                    || matches!(n.as_str(), "getClass" | "toString" | "hashCode" | "copy")
            }) || self
                .implicits
                .nested()
                .iter()
                .any(|(n, _)| fields.contains(n.trim_end_matches(".apply")));
            if uses_this
                && self
                    .scope
                    .as_ref()
                    .is_some_and(|s| s.slots.contains_key("this"))
                && !captures.iter().any(|c| c == "this")
            {
                captures.push("this".to_string());
            }
        }

        // The enclosing `def`'s own `using` parameters are frame slots, and a
        // given the body resolves (a `summon`, or an implicit argument the body
        // supplies to a call) is a read of one — captured like any free name.
        if let Some(scope) = self.scope.as_ref() {
            for (n, _) in self.implicits.iter() {
                if scope.slots.contains_key(n) && !captures.contains(n) && !params.contains(n) {
                    captures.push(n.clone());
                }
            }
        }

        // Which captures are boxed cells in the enclosing frame — the closure
        // body must go through `CELL_GET`/`CELL_SET` for exactly those.
        let boxed: HashSet<String> = match self.scope.as_ref() {
            Some(scope) => captures
                .iter()
                .filter(|c| scope.boxed.contains(*c))
                .cloned()
                .collect(),
            None => HashSet::new(),
        };

        // A `{ case … }` literal is a `PartialFunction`: a second subroutine
        // answers `isDefinedAt`. It re-uses the same parameter and capture
        // layout, so the one capture list serves both bodies.
        let id = self.closures_seen;
        self.closures_seen += 1;
        let name_idx = self.b.add_name(&format!("$closure_{id}"));
        let defined_idx = match (partial, defined_at_body(body)) {
            (true, Some(test)) => {
                let idx = self.b.add_name(&format!("$defined_{id}"));
                self.pending_closures.push_back(PendingClosure {
                    name_idx: idx,
                    params: params.to_vec(),
                    captures: captures.clone(),
                    boxed: boxed.clone(),
                    body: test,
                    current_class: self.current_class.clone(),
                    current_object: self.current_object.clone(),
                    entry_this: self.entry_this.clone(),
                    by_name: self.by_name.clone(),
                    lazies: self.lazies.clone(),
                    widths: self.widths.clone(),
                    param_widths: self.lambda_param_widths.clone(),
                    implicits: self.implicits.clone(),
                });
                Some(idx)
            }
            _ => None,
        };

        // Push name index, param count, the pair-result flag, then each captured
        // value (read from the enclosing frame) so MAKE_CLOSURE stores them in
        // the handle. A partial function pushes its `isDefinedAt` name index too,
        // and MAKE_PARTIAL reads that one extra leading operand.
        self.b.emit(Op::LoadInt(name_idx as i64), 0);
        self.b.emit(Op::LoadInt(params.len() as i64), 0);
        self.b.emit(Op::LoadInt(body_flags(body)), 0);
        if let Some(idx) = defined_idx {
            self.b.emit(Op::LoadInt(idx as i64), 0);
        }
        for cap in &captures {
            let place = self.resolve_place(cap);
            self.emit_load(place);
        }
        let (builtin, extra) = match defined_idx {
            Some(_) => (crate::host::MAKE_PARTIAL, 4),
            None => (crate::host::MAKE_CLOSURE, 3),
        };
        self.b
            .emit(Op::CallBuiltin(builtin, captures.len() as u8 + extra), 0);
        self.pending_closures.push_back(PendingClosure {
            name_idx,
            params: params.to_vec(),
            captures,
            boxed,
            body: body.clone(),
            current_class: self.current_class.clone(),
            current_object: self.current_object.clone(),
            entry_this: self.entry_this.clone(),
            by_name: self.by_name.clone(),
            lazies: self.lazies.clone(),
            widths: self.widths.clone(),
            param_widths: self.lambda_param_widths.clone(),
            implicits: self.implicits.clone(),
        });
        Ok(())
    }

    /// Emit a queued lambda body as a subroutine region: bind parameters then
    /// captured upvalues into frame slots, lower the body as the (single-value)
    /// result, and end with a `ReturnValue`.
    fn emit_closure(&mut self, pc: PendingClosure) -> Result<(), String> {
        // A lambda declares no return type, whatever `def` it was written in.
        let saved_ret = (self.ret_conv.take(), self.ret_ty.take());
        let r = self.emit_closure_body(pc);
        (self.ret_conv, self.ret_ty) = saved_ret;
        r
    }

    fn emit_closure_body(&mut self, pc: PendingClosure) -> Result<(), String> {
        let ip = self.b.current_pos();
        self.b.add_sub_entry(pc.name_idx, ip);

        let mut slots = HashMap::new();
        for (i, p) in pc.params.iter().enumerate() {
            slots.insert(p.clone(), i as u16);
        }
        for (j, cap) in pc.captures.iter().enumerate() {
            slots.insert(cap.clone(), (pc.params.len() + j) as u16);
        }
        let total = pc.params.len() + pc.captures.len();
        // A captured cell stays a cell inside the closure, and a `var` this body
        // declares gets boxed for exactly the same reason the enclosing frame's
        // would: a lambda nested one level deeper assigns it.
        let mut boxed = pc.boxed.clone();
        boxed.extend(boxed_vars_expr(
            &pc.body,
            &self.by_name_callees,
            &self.default_refs,
        ));
        let saved_scope = self.scope.replace(Scope {
            slots,
            next_slot: total as u16,
            boxed,
        });
        let saved_vals = std::mem::take(&mut self.vals);
        let mut lazies = pc.lazies;
        for p in &pc.params {
            lazies.remove(p);
        }
        let saved_lazies = std::mem::replace(&mut self.lazies, lazies);
        // The enclosing scope's widths travel into the body, so a captured
        // `var n = 0` is still known to be an `Int` here.
        let saved_widths = std::mem::replace(&mut self.widths, pc.widths);
        let saved_implicits = std::mem::replace(&mut self.implicits, pc.implicits);
        // A context function's parameters are givens, nested inside the scope
        // the function was written in.
        let context: Vec<(String, String)> = pc
            .params
            .iter()
            .filter(|p| p.starts_with(crate::parser::CONTEXT_PARAM))
            .filter_map(|p| Some((p.clone(), p.split_once(':')?.1.to_string())))
            .collect();
        if !context.is_empty() {
            self.implicits.nest(context);
        }
        for (i, p) in pc.params.iter().enumerate() {
            self.vals.insert(p.clone(), true);
            // A parameter SHADOWS any enclosing binding of the same name. Its own
            // width is the one the call site inferred from the collection being
            // traversed (`xs.map(x => …)` over a `List[Int]` makes `x` an `Int`);
            // where that could not be proven it is unknown rather than inherited,
            // because inheriting would claim a width the parameter does not have.
            match pc.param_widths.get(i) {
                Some(w) => {
                    self.widths.insert(p.clone(), w.clone());
                }
                None => {
                    self.widths.remove(p);
                }
            }
        }
        let saved_class = std::mem::replace(&mut self.current_class, pc.current_class);
        let saved_object = std::mem::replace(&mut self.current_object, pc.current_object);
        let saved_entry = std::mem::replace(&mut self.entry_this, pc.entry_this);
        // A parameter of this closure shadows an enclosing by-name parameter of
        // the same name, and is an ordinary value.
        let mut by_name = pc.by_name;
        for p in &pc.params {
            by_name.remove(p);
        }
        let saved_by_name = std::mem::replace(&mut self.by_name, by_name);

        // Prologue: pop the pushed params + captures (top-down) into their slots.
        for i in (0..total).rev() {
            self.b.emit(Op::SetSlot(i as u16), 0);
        }
        // A closure body is its own unwind boundary (see `unwind_check`), but
        // NOT a method boundary: a `return` inside it belongs to the enclosing
        // `def`, so the frame is `Lambda` and lets a non-local return through.
        self.push_unwind(UnwindKind::Lambda);
        let saved_lambda = self.in_lambda;
        self.in_lambda = true;
        self.open_expr(&pc.body)?;
        self.in_lambda = saved_lambda;
        self.pop_unwind_to(self.b.current_pos());
        self.b.emit(Op::ReturnValue, 0);

        self.scope = saved_scope;
        self.vals = saved_vals;
        self.lazies = saved_lazies;
        self.widths = saved_widths;
        self.current_class = saved_class;
        self.current_object = saved_object;
        self.entry_this = saved_entry;
        self.by_name = saved_by_name;
        self.implicits = saved_implicits;
        Ok(())
    }

    /// Lower `if (cond) then [else els]` in value position: both branches leave
    /// exactly one value on the stack; a missing `else` leaves `Unit`.
    fn if_expr(&mut self, cond: &Expr, then: &Expr, els: Option<&Expr>) -> Result<(), String> {
        self.expr(cond)?;
        let jf = self.b.emit(Op::JumpIfFalse(0), 0);
        self.expr(then)?;
        let jend = self.b.emit(Op::Jump(0), 0);
        let else_start = self.b.current_pos();
        self.b.patch_jump(jf, else_start);
        match els {
            Some(e) => self.expr(e)?,
            None => {
                self.emit_unit(0);
            }
        }
        let end = self.b.current_pos();
        self.b.patch_jump(jend, end);
        Ok(())
    }

    /// Lower a block used as an expression: run every statement but the last for
    /// effect, and leave the last statement's value on the stack (its expression
    /// value, or `Unit` for a non-expression last statement or an empty block).
    fn block_expr(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        let depth = self.implicits.starts.len();
        let r = self.block_value(stmts);
        self.implicits.unnest(depth);
        r
    }

    /// [`Self::block_expr`], the givens the block declares left in scope.
    fn block_value(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        let Some((last, init)) = stmts.split_last() else {
            self.emit_unit(0);
            return Ok(());
        };
        for s in init {
            self.stmt(s)?;
        }
        if let Some(e) = compound_as_value(last) {
            return self.expr(&e);
        }
        match &last.kind {
            // A trailing expression (including `println`, which leaves `Unit`) is
            // the block's value.
            StmtKind::Expr(e) => self.expr(e)?,
            // A trailing `if` is the block's value too — Scala's `if` is an
            // EXPRESSION everywhere, so `{ val a = 1; if (a > 0) "p" else "n" }`
            // is `"p"`, not `()`. The parser files an `if` in statement position
            // as [`StmtKind::If`] rather than an [`Expr::If`], so without this
            // arm it fell to the run-for-effect case below and every such block
            // answered `()` — silently, and in the shape a brace-argument lambda
            // body most often takes (`xs.map { x => if (p(x)) a else b }`
            // answered `List((), ())`). The `def`-body path already reads it as a
            // value (see [`Compiler::tail`]); this is the same reading for a
            // block that is not a function body. A branch-less `if` still yields
            // `Unit`, as in Scala.
            StmtKind::If { cond, then, els } => {
                self.expr(cond)?;
                let jf = self.b.emit(Op::JumpIfFalse(0), 0);
                self.block_expr(then)?;
                let jend = self.b.emit(Op::Jump(0), 0);
                let else_start = self.b.current_pos();
                self.b.patch_jump(jf, else_start);
                if els.is_empty() {
                    self.emit_unit(0);
                } else {
                    self.block_expr(els)?;
                }
                let end = self.b.current_pos();
                self.b.patch_jump(jend, end);
            }
            // A non-expression last statement runs for effect; the block is `Unit`.
            _ => {
                self.stmt(last)?;
                self.emit_unit(0);
            }
        }
        Ok(())
    }

    /// Lower `scrutinee match { arms }`. The scrutinee is evaluated once into a
    /// synthetic local; arms are tried top-to-bottom. Each arm tests its pattern
    /// (jumping to the next arm on mismatch), binds any variable, checks its
    /// guard, then leaves its body's value and jumps to the end. Falling off the
    /// last arm raises `scala.MatchError` (via [`crate::host::SMATCHERR`]).
    fn match_expr(&mut self, scrut: &Expr, arms: &[MatchArm]) -> Result<(), String> {
        self.expr(scrut)?;
        let shape = self.shape(scrut);
        self.match_counter += 1;
        let sname = format!(" match_{}", self.match_counter);
        let splace = self.declare_place(&sname);
        self.emit_store(splace);

        let mut end_jumps = Vec::new();
        for arm in arms {
            let mut fail_jumps = Vec::new();
            self.bind_shapes(&arm.pat, shape.as_deref());
            self.match_pattern(&arm.pat, splace, &mut fail_jumps)?;
            if let Some(g) = &arm.guard {
                self.expr(g)?;
                fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
            }
            self.block_expr(&arm.body)?;
            end_jumps.push(self.b.emit(Op::Jump(0), 0));
            let next = self.b.current_pos();
            for jf in fail_jumps {
                self.b.patch_jump(jf, next);
            }
        }
        // No arm matched: raise MatchError with the scrutinee. The builtin faults
        // (halting the VM) but still returns a value to keep the stack balanced.
        self.emit_load(splace);
        self.b.emit(Op::CallBuiltin(crate::host::SMATCHERR, 1), 0);
        let end = self.b.current_pos();
        for je in end_jumps {
            self.b.patch_jump(je, end);
        }
        Ok(())
    }

    /// Lower `try body [catch { case … }] [finally fin]` as a value.
    ///
    /// The shape, in order:
    ///
    /// ```text
    ///   EXC_ENTER                 ; raises now park instead of halting
    ///   <body>            -> res  ; unwind checks inside jump to `dispatch`
    ///   EXC_EXIT                  ; normal exit
    ///   Jump fin
    /// dispatch:                   ; exceptional exit — `res` is Unit
    ///   EXC_EXIT                  ; a raise in a handler is *not* caught here
    ///   <catch arms>      -> res  ; each arm: EXC_MATCH, then EXC_TAKE to bind
    /// fin:
    ///   EXC_STASH                 ; park any still-in-flight exception …
    ///   <finalizer>               ; … so the finalizer runs to completion …
    ///   EXC_UNSTASH               ; … then resume unwinding it
    ///   load res
    /// ```
    ///
    /// The result travels in a synthetic local rather than on the operand stack
    /// because the exceptional path enters at `dispatch` from an arbitrary
    /// statement boundary inside the body, where nothing has been pushed.
    ///
    /// The handler arms run under their own `Try` frame targeting `fin`, so an
    /// exception thrown *by* a handler still runs the `finally` before
    /// propagating — the JVM's ordering.
    fn try_expr(
        &mut self,
        body: &[Stmt],
        catches: &[MatchArm],
        finalizer: Option<&[Stmt]>,
    ) -> Result<(), String> {
        self.try_counter += 1;
        let res = self.declare_place(&format!(" try_{}", self.try_counter));

        self.b.emit(Op::CallBuiltin(crate::host::EXC_ENTER, 0), 0);
        self.b.emit(Op::Pop, 0);

        self.push_unwind(UnwindKind::Try);
        self.block_expr(body)?;
        self.emit_store(res);
        // The body's own trailing expression has no statement after it, so emit
        // the check here — a raise in the last expression must still dispatch.
        self.unwind_check();
        self.b.emit(Op::CallBuiltin(crate::host::EXC_EXIT, 0), 0);
        self.b.emit(Op::Pop, 0);
        let j_normal = self.b.emit(Op::Jump(0), 0);

        let dispatch = self.b.current_pos();
        self.pop_unwind_to(dispatch);
        self.b.emit(Op::LoadUndef, 0);
        self.emit_store(res);
        self.b.emit(Op::CallBuiltin(crate::host::EXC_EXIT, 0), 0);
        self.b.emit(Op::Pop, 0);

        self.push_unwind(UnwindKind::Try);
        let mut handled_jumps = Vec::new();
        for arm in catches {
            // A pattern other than a type test or a bare binding — `case
            // NonFatal(e)`, `case MyErr(code)` — takes whatever is in flight
            // and is then matched like any `match` arm; a mismatch puts the
            // exception back, exactly as a rejecting guard does.
            let extractor = !matches!(
                arm.pat,
                Pattern::Typed { .. } | Pattern::Bind(_) | Pattern::Wildcard
            );
            let ty = if extractor {
                "Throwable"
            } else {
                catch_type_name(&arm.pat)
            };
            let c = self.b.add_constant(Value::str(ty.to_string()));
            self.b.emit(Op::LoadConst(c), 0);
            self.b.emit(Op::CallBuiltin(crate::host::EXC_MATCH, 1), 0);
            let j_type = self.b.emit(Op::JumpIfFalse(0), 0);
            // The type matched. Consume the exception *before* the guard runs:
            // while one is in flight every side-effecting builtin is suppressed,
            // so a guard like `if e.getMessage.length > 1` would read `null`
            // instead of dispatching. Keep a copy in a temporary so a guard that
            // rejects the arm can put it back.
            self.obj_counter += 1;
            let held = self.declare_place(&format!(" exc_{}", self.obj_counter));
            self.b.emit(Op::CallBuiltin(crate::host::EXC_TAKE, 0), 0);
            self.emit_store(held);
            let mut rejects = Vec::new();
            self.bind_shapes(&arm.pat, None);
            if extractor {
                self.match_pattern(&arm.pat, held, &mut rejects)?;
            } else if let Some(name) = catch_binding(&arm.pat) {
                let p = self.declare_place(name);
                self.emit_load(held);
                self.emit_store(p);
            }
            if let Some(g) = &arm.guard {
                self.expr(g)?;
                rejects.push(self.b.emit(Op::JumpIfFalse(0), 0));
            }
            self.block_expr(&arm.body)?;
            self.emit_store(res);
            self.unwind_check();
            handled_jumps.push(self.b.emit(Op::Jump(0), 0));
            // The pattern or the guard rejected the arm: re-arm the exception
            // and fall through to the next one, which must still see it.
            if !rejects.is_empty() {
                let at = self.b.current_pos();
                for j in rejects {
                    self.b.patch_jump(j, at);
                }
                self.emit_load(held);
                self.b.emit(Op::CallBuiltin(crate::host::EXC_RESTORE, 1), 0);
                self.b.emit(Op::Pop, 0);
            }
            let next = self.b.current_pos();
            self.b.patch_jump(j_type, next);
        }
        // Falling off the last arm leaves the exception in flight: it is
        // unhandled here and keeps unwinding after the `finally` runs.

        let fin = self.b.current_pos();
        self.pop_unwind_to(fin);
        for j in handled_jumps {
            self.b.patch_jump(j, fin);
        }
        self.b.patch_jump(j_normal, fin);

        if let Some(f) = finalizer {
            self.b.emit(Op::CallBuiltin(crate::host::EXC_STASH, 0), 0);
            self.b.emit(Op::Pop, 0);
            // A raise inside the finalizer jumps straight to `EXC_UNSTASH`,
            // which keeps the *new* exception and discards the parked one —
            // exactly the JVM rule, and it stops the stash from leaking.
            self.push_unwind(UnwindKind::Try);
            for s in f {
                self.stmt(s)?;
            }
            let unstash = self.b.current_pos();
            self.pop_unwind_to(unstash);
            self.b.emit(Op::CallBuiltin(crate::host::EXC_UNSTASH, 0), 0);
            self.b.emit(Op::Pop, 0);
        }
        self.emit_load(res);
        Ok(())
    }

    /// Match one pattern against the value in `vplace`, pushing a
    /// `JumpIfFalse` onto `fail_jumps` at each point that must branch to the next
    /// arm on mismatch. Recurses for constructor sub-patterns.
    fn match_pattern(
        &mut self,
        pat: &Pattern,
        vplace: Place,
        fail_jumps: &mut Vec<usize>,
    ) -> Result<(), String> {
        match pat {
            Pattern::Wildcard => {}
            Pattern::Bind(name) => self.bind_pattern_name(name, vplace),
            Pattern::Literal(lit) => {
                self.emit_load(vplace);
                self.expr(lit)?;
                self.b.emit(Op::NumEq, 0);
                fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
            }
            Pattern::Typed { name, ty } => {
                self.emit_load(vplace);
                let c = self.b.add_constant(Value::str(ty.clone()));
                self.b.emit(Op::LoadConst(c), 0);
                self.b.emit(Op::CallBuiltin(crate::host::SISTYPE, 2), 0);
                fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
                if name != "_" {
                    self.type_binder(name, Some(ty));
                    // A typed pattern on an integral type binds the NUMBER: a box
                    // widened to `Any` is opened (`case l: Long => l * 2`).
                    if matches!(
                        simple_type_name_of(ty),
                        "Int" | "Integer" | "Long" | "Short" | "Byte"
                    ) {
                        self.match_counter += 1;
                        let t = format!(" unboxed_{}", self.match_counter);
                        let tp = self.declare_place(&t);
                        self.emit_load(vplace);
                        self.b.emit(Op::CallBuiltin(crate::host::UNBOX, 1), 0);
                        self.emit_store(tp);
                        self.bind_pattern_name(name, tp);
                    } else {
                        self.bind_pattern_name(name, vplace);
                    }
                }
            }
            Pattern::Stable(name) => {
                // `case Nil =>` — the empty `List`. Tested by runtime shape
                // rather than by `==` against a materialized object, because
                // `Nil` is a collection value, not a case singleton.
                if name == "Nil" && !self.objects.contains_key(name) {
                    self.emit_type_test(vplace, "Nil", fail_jumps);
                } else {
                    // `case None =>` / a stable-identifier pattern: `scrut == <value>`.
                    // The value is a singleton object or, for a capitalized
                    // `val Lim = 3`, that binding.
                    self.emit_load(vplace);
                    let is_bound = self.vals.contains_key(name)
                        || self
                            .scope
                            .as_ref()
                            .is_some_and(|s| s.slots.contains_key(name))
                        || self.global_binds.contains(name);
                    if is_bound && !self.objects.contains_key(name) {
                        self.var_ref(name)?;
                    } else if let Some(q) = (!self.objects.contains_key(name))
                        .then(|| self.imported(name, &[], 0))
                        .flatten()
                    {
                        // `import Color._` then `case Red =>`.
                        self.expr(&q)?;
                    } else {
                        self.materialize_object(name)?;
                    }
                    self.b.emit(Op::NumEq, 0);
                    fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
                }
            }
            // `case n @ p =>` — bind the whole scrutinee, then match `p`. The
            // binding is emitted first; it is only ever *read* from the arm body,
            // which runs solely when `p` matched too, so the order is unobservable.
            Pattern::At { name, pat } => {
                self.bind_pattern_name(name, vplace);
                self.match_pattern(pat, vplace, fail_jumps)?;
            }
            // `case a | b | c =>` — the first branch that matches wins. Each
            // non-final branch gets its own failure list, patched to the start of
            // the next branch; only the last branch's failures reach the arm's.
            Pattern::Alt(alts) => {
                let mut matched = Vec::new();
                for (i, alt) in alts.iter().enumerate() {
                    if i + 1 == alts.len() {
                        self.match_pattern(alt, vplace, fail_jumps)?;
                        break;
                    }
                    let mut local = Vec::new();
                    self.match_pattern(alt, vplace, &mut local)?;
                    matched.push(self.b.emit(Op::Jump(0), 0));
                    let next = self.b.current_pos();
                    for j in local {
                        self.b.patch_jump(j, next);
                    }
                }
                let end = self.b.current_pos();
                for j in matched {
                    self.b.patch_jump(j, end);
                }
            }
            // `case h :: t =>` — a non-empty `List`, destructured into head/tail.
            Pattern::Cons(head, tail) => {
                self.emit_type_test(vplace, "::", fail_jumps);
                let hp = self.bind_accessor(vplace, "head", "hd");
                self.match_pattern(head, hp, fail_jumps)?;
                let tp = self.bind_accessor(vplace, "tail", "tl");
                self.match_pattern(tail, tp, fail_jumps)?;
            }
            // A bare `_*` outside a sequence pattern is not Scala.
            Pattern::Rest(_) => {
                return Err(
                    "scalars: `_*` is only valid as the last element of a sequence pattern"
                        .to_string(),
                )
            }
            Pattern::Tuple(elems) => {
                // Arity test, then bind each element through the `_1`.. accessors.
                self.emit_load(vplace);
                let tn = self
                    .b
                    .add_constant(Value::str(format!("Tuple{}", elems.len())));
                self.b.emit(Op::LoadConst(tn), 0);
                self.b.emit(Op::CallBuiltin(crate::host::SISTYPE, 2), 0);
                fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
                for (i, elem) in elems.iter().enumerate() {
                    self.emit_load(vplace);
                    let acc = self.b.add_constant(Value::str(format!("_{}", i + 1)));
                    self.b.emit(Op::LoadConst(acc), 0);
                    self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
                    self.obj_counter += 1;
                    let ep = self.declare_place(&format!(" tup_{}", self.obj_counter));
                    self.emit_store(ep);
                    self.match_pattern(elem, ep, fail_jumps)?;
                }
            }
            // `case h +: t =>` / `case init :+ last =>` — the
            // `scala.collection` extractors over any non-empty sequence, which
            // split off the first or the last element. The parts keep the
            // receiver's kind (`init` of a `Vector` is a `Vector`), because
            // they come from its own `tail`/`init`.
            Pattern::Constructor { name, elems }
                if matches!(name.as_str(), "+:" | ":+" | "#::" | "*:")
                    && elems.len() == 2
                    && !self.classes.contains_key(name) =>
            {
                // `#::` (`LazyList.#::.unapply`) accepts only a `LazyList`, split
                // into `head` and `tail` like `+:`.
                // `*:` splits a tuple, whose type test already says non-empty.
                let ty = match name.as_str() {
                    "#::" => "LazyList",
                    "*:" => "NonEmptyTuple",
                    _ => "Seq",
                };
                self.emit_type_test(vplace, ty, fail_jumps);
                if name != "*:" {
                    let ne = self.bind_accessor(vplace, "nonEmpty", "ne");
                    self.emit_load(ne);
                    fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
                }
                let (first, second) = if name != ":+" {
                    ("head", "tail")
                } else {
                    ("init", "last")
                };
                let a = self.bind_accessor(vplace, first, "sx");
                self.match_pattern(&elems[0], a, fail_jumps)?;
                let b = self.bind_accessor(vplace, second, "sx");
                self.match_pattern(&elems[1], b, fail_jumps)?;
            }
            Pattern::Constructor { name, elems } => {
                // Scala's derived `unapply` exposes the primary-constructor
                // parameters only — the leading prefix of the record.
                let fields = match self.classes.get(name) {
                    // (Of the FIRST parameter list, when there are several.)
                    Some(meta) => {
                        let n = self.first_lists.get(name).copied().unwrap_or(meta.arity);
                        meta.field_names[..n].to_vec()
                    }
                    // `case List(a, b) =>` / `Seq(…)` / `Vector(…)` / `Array(…)`
                    // are sequence patterns, matched on shape and length rather
                    // than against a record's fields.
                    None if seq_pattern_ctor(name) => {
                        return self.match_seq_pattern(name, elems, vplace, fail_jumps)
                    }
                    // Not a type — so it is an extractor named by a *value*,
                    // Scala's stable-identifier pattern. The only one here is a
                    // `Regex` (`val p = "…".r; case p(a, b) => …`), and which
                    // value it is can only be known at run time, so the match
                    // becomes an `unapplySeq` call. A name that turns out not to
                    // be an extractor reports the same message from the host.
                    None => return self.match_extractor_pattern(name, elems, vplace, fail_jumps),
                };
                if elems.len() != fields.len() {
                    return Err(format!(
                        "scalars: wrong number of arguments for constructor pattern `{name}` (expected {}, found {})",
                        fields.len(),
                        elems.len()
                    ));
                }
                // Class-tag test: `OBJ_CLASS(scrut) == name`.
                self.emit_load(vplace);
                self.b.emit(Op::CallBuiltin(crate::host::OBJ_CLASS, 1), 0);
                let c = self.b.add_constant(Value::str(name.clone()));
                self.b.emit(Op::LoadConst(c), 0);
                self.b.emit(Op::NumEq, 0);
                fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
                // Bind each field position against its sub-pattern.
                for (elem, fname) in elems.iter().zip(&fields) {
                    self.emit_load(vplace);
                    let fc = self.b.add_constant(Value::str(fname.clone()));
                    self.b.emit(Op::LoadConst(fc), 0);
                    self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
                    self.obj_counter += 1;
                    let fp = self.declare_place(&format!(" fld_{}", self.obj_counter));
                    self.emit_store(fp);
                    if let Pattern::Bind(n) | Pattern::At { name: n, .. } = elem {
                        let ty = self.classes[name].field_types.get(fname).cloned();
                        self.type_binder(n, ty.as_deref());
                    }
                    self.match_pattern(elem, fp, fail_jumps)?;
                }
            }
        }
        Ok(())
    }

    /// Give the pattern variable `name` the static type `ty` when that names a
    /// class of the program, which is what supplies a method called on it with
    /// its defaults and its implicit clause. Any other type — a type parameter
    /// reads like one — leaves it as [`Compiler::bind_shapes`] typed it.
    fn type_binder(&mut self, name: &str, ty: Option<&str>) {
        if let Some(t) = ty.filter(|t| self.classes.contains_key(&base_type(t))) {
            let w = self.binding_width(Some(t), None);
            self.widths.insert(name.to_string(), w);
        }
    }

    /// Bind a pattern variable `name` to the value at `vplace`. A frame holds
    /// one slot per NAME, so when a `var` of the same name elsewhere in the
    /// frame lives in a heap cell (see [`boxed_vars`]), every read of the name
    /// goes through `CELL_GET` and this binding has to be a cell too.
    fn bind_pattern_name(&mut self, name: &str, vplace: Place) {
        let p = self.declare_place(name);
        self.emit_load(vplace);
        if self.is_boxed(name) {
            self.b.emit(Op::CallBuiltin(crate::host::CELL_NEW, 1), 0);
        }
        self.emit_store(p);
    }

    /// A constructor pattern whose name is a value rather than a type — Scala's
    /// stable-identifier extractor, `case p(a, b) =>` where `p` is a `Regex`.
    ///
    /// Emits `UNAPPLY_SEQ(p, scrut, arity)`, which answers the bound values or
    /// `null` for no match, tests that, and binds each sub-pattern from the
    /// result. The extractor is loaded as an ordinary variable read, so it
    /// follows the same scoping as any other reference to `p`.
    fn match_extractor_pattern(
        &mut self,
        name: &str,
        elems: &[Pattern],
        vplace: Place,
        fail_jumps: &mut Vec<usize>,
    ) -> Result<(), String> {
        // A USER extractor — an `object` declaring `unapply` or `unapplySeq`.
        // Answered before the regex path, which is what the builtin below
        // handles, because the two are told apart by the extractor's
        // DECLARATION rather than by its runtime value.
        if let Some(m) = self.user_extractor(name) {
            return self.match_user_extractor(name, &m, elems, vplace, fail_jumps);
        }
        // `scala.util.control.NonFatal(e)` — a test, not a destructuring: it
        // binds the scrutinee itself when it is a non-fatal throwable. Only
        // when no binding of that name is in scope, which would shadow it.
        if matches!(name, "NonFatal" | "scala.util.control.NonFatal")
            && !self
                .scope
                .as_ref()
                .is_some_and(|s| s.slots.contains_key(name))
        {
            let [inner] = elems else {
                return Err(format!(
                    "scalars: wrong number of arguments for pattern `NonFatal` (expected 1, found {})",
                    elems.len()
                ));
            };
            self.emit_load(vplace);
            self.b.emit(Op::CallBuiltin(crate::host::NONFATAL, 1), 0);
            fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
            return self.match_pattern(inner, vplace, fail_jumps);
        }
        // `case id"…"`: the extractor is `StringContext(parts…).id`.
        if let Some(rest) = name.strip_prefix(crate::parser::SCPAT_PATTERN) {
            let mut fields = rest.split('\u{1}');
            let id = fields.next().unwrap_or_default().to_string();
            let extractor = Expr::Method {
                recv: Box::new(Expr::Call {
                    name: "StringContext".to_string(),
                    args: fields.map(|p| Expr::Str(p.to_string())).collect(),
                    line: 0,
                }),
                name: id,
                args: Vec::new(),
                line: 0,
            };
            self.expr(&extractor)?;
        } else {
            match name.strip_prefix(crate::parser::SGLOB_PATTERN) {
                // An `s"…"` pattern: the extractor is the list of literal parts.
                Some(parts) => {
                    let parts: Vec<Value> = parts
                        .split('\u{1}')
                        .map(|p| Value::str(p.to_string()))
                        .collect();
                    let c = self.b.add_constant(Value::Array(parts.into()));
                    self.b.emit(Op::LoadConst(c), 0);
                }
                None => self.var_ref(name)?,
            }
        }
        self.emit_load(vplace);
        self.b.emit(Op::LoadInt(elems.len() as i64), 0);
        // The source name, so a non-extractor reports the identifier written.
        let nc = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nc), 0);
        self.b.emit(Op::CallBuiltin(crate::host::UNAPPLY_SEQ, 4), 0);
        self.obj_counter += 1;
        let rp = self.declare_place(&format!(" unapp_{}", self.obj_counter));
        self.emit_store(rp);
        // No match is `null`; anything else is the tuple of bound values.
        self.emit_load(rp);
        self.b.emit(Op::LoadUndef, 0);
        self.b.emit(Op::NumNe, 0);
        fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
        // Bound positions come back as a tuple, read through the same `_1`..
        // accessors a tuple pattern uses.
        for (i, elem) in elems.iter().enumerate() {
            self.emit_load(rp);
            let acc = self.b.add_constant(Value::str(format!("_{}", i + 1)));
            self.b.emit(Op::LoadConst(acc), 0);
            self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
            self.obj_counter += 1;
            let ep = self.declare_place(&format!(" unappel_{}", self.obj_counter));
            self.emit_store(ep);
            self.match_pattern(elem, ep, fail_jumps)?;
        }
        Ok(())
    }

    /// The companion object a `Pt.m` selects: `Some("Pt$")` when `recv` is the
    /// bare name of a class whose companion declares `m` as a `def` or `val`.
    /// The `Owner$m` signature key of the user member `recv.name` resolves to,
    /// when this frontend can tell which declaration that is.
    ///
    /// A singleton receiver names its object. A receiver of a statically known
    /// user class names the first declaration along that class's
    /// linearization. Any other receiver — the class is only known at run time
    /// — answers only when EVERY user declaration of `name` agrees on its
    /// parameter list, because the adaptation is fixed here, before dispatch.
    /// A built-in receiver answers `None`.
    fn member_call_key(&self, recv: &Expr, name: &str, named: bool) -> Option<String> {
        if let Expr::Var(o) = recv {
            let o = self.companions.get(o).unwrap_or(o);
            if let Some(meta) = self.objects.get(o) {
                let key = method_sub_name(o, name);
                return (meta.methods.contains(name) && self.func_sig.contains_key(&key))
                    .then_some(key);
            }
        }
        let owners: Vec<&String> = self.classes.keys().chain(self.objects.keys()).collect();
        match self.static_type_name(recv) {
            Some(t) => {
                let t = base_type(&t);
                let meta = self.classes.get(&t)?;
                std::iter::once(&t)
                    .chain(meta.supers.iter())
                    .map(|o| method_sub_name(o, name))
                    .find(|k| self.func_sig.contains_key(k))
            }
            // Short of arguments, an untyped receiver may as well be a library
            // value whose own method shares the name (`xs.take(2)` beside a
            // user `def take(n: Int, m: Int = 0)`); only a NAMED argument,
            // which no library call here accepts, says it is a user member.
            None if !named => None,
            None => {
                let keys: Vec<String> = owners
                    .into_iter()
                    .map(|o| method_sub_name(o, name))
                    .filter(|k| self.func_sig.contains_key(k))
                    .collect();
                let first = keys.first()?;
                let (p0, s0, _) = &self.func_sig[first];
                keys.iter()
                    .all(|k| {
                        let (p, s, _) = &self.func_sig[k];
                        p == p0 && s == s0
                    })
                    .then(|| first.clone())
            }
        }
    }

    /// A call on the user member `key` (an `Owner$m` signature) written with
    /// named arguments, or short of its declared parameters: the adaptation a
    /// `def` call gets — named arguments placed, defaults spliced, the implicit
    /// clause supplied — then the call re-lowered on `recv` with the full list.
    ///
    /// `None` when there is nothing to adapt, and for a call this cannot
    /// complete — a method VALUE (`xs.map(o.f)`), or a curried clause applied
    /// later — which keeps its old lowering.
    fn adapt_member_call(
        &mut self,
        key: &str,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Option<Result<(), String>> {
        let (params, _, captured) = &self.func_sig[key];
        let visible = params.len() - captured;
        let named = args.iter().any(|a| matches!(a, Expr::NamedArg { .. }));
        let unpacked = self.unpacked_params(key, args);
        if !named && args.len() >= visible && unpacked.is_empty() {
            return None;
        }
        let (mut adapted, defaulted) = self
            .adapt_args(key, args, line)
            .ok()
            .filter(|(adapted, _)| adapted.len() == visible)?;
        for i in unpacked {
            let arg = std::mem::replace(&mut adapted[i], Expr::Null);
            adapted[i] = Expr::Collection {
                targs: Vec::new(),
                ctor: PACKED.to_string(),
                elems: vec![arg],
            };
        }
        let rebound =
            self.rebind_defaults(key, &adapted, &defaulted, Some(recv), |full| Expr::Method {
                recv: Box::new(Expr::Var("$recv".to_string())),
                name: name.to_string(),
                args: full,
                line,
            });
        Some(match rebound {
            Some(e) => self.expr(&e),
            None => self.method(recv, name, &adapted, line),
        })
    }

    /// The positions of `key`'s repeated and by-name parameters for which `args`
    /// still holds what was written, rather than the sequence or thunk
    /// [`Self::adapt_member_call`] passes for it.
    fn unpacked_params(&self, key: &str, args: &[Expr]) -> Vec<usize> {
        let Some((_, sig, _)) = self.func_sig.get(key) else {
            return Vec::new();
        };
        let packed =
            |i: usize| matches!(args.get(i), Some(Expr::Collection { ctor, .. }) if ctor == PACKED);
        (0..sig.len())
            .filter(|&i| (sig[i].vararg || sig[i].by_name) && !packed(i))
            .collect()
    }

    /// `args` completed for a call on `owner`'s `name` that is short of them:
    /// its implicit clause and its defaults. `None` when nothing is missing,
    /// when something cannot be supplied, and when a default reads another
    /// parameter or member, which needs [`Self::adapt_member_call`]'s bindings.
    fn fill_member_args(
        &self,
        owner: &str,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Option<Vec<Expr>> {
        let key = method_sub_name(owner, name);
        let (params, _, captured) = self.func_sig.get(&key)?;
        let visible = params.len() - captured;
        if args.len() >= visible && self.unpacked_params(&key, args).is_empty() {
            return None;
        }
        let (full, defaulted) = self.adapt_args(&key, args, line).ok()?;
        let bound = self.rebind_defaults(&key, &full, &defaulted, None, |_| Expr::Null);
        (full.len() == visible && bound.is_none()).then_some(full)
    }

    fn companion_member(&self, recv: &Expr, name: &str) -> Option<String> {
        let Expr::Var(c) = recv else { return None };
        let obj = self.companions.get(c)?;
        let meta = self.objects.get(obj)?;
        (meta.methods.contains(name) || meta.vals.contains(name)).then(|| obj.clone())
    }

    /// The extractor method an `object` named `name` declares, if any.
    /// `unapplySeq` is preferred, as Scala prefers it, so an object declaring
    /// both binds a variable-length pattern.
    fn user_extractor(&self, name: &str) -> Option<String> {
        let meta = self.objects.get(name)?;
        for m in ["unapplySeq", "unapply"] {
            if meta.methods.contains(m) {
                return Some(m.to_string());
            }
        }
        None
    }

    /// `case Name(a, b) =>` where `Name` is an `object` declaring `unapply` or
    /// `unapplySeq`.
    ///
    /// The extractor is CALLED with the scrutinee and answers an `Option`. A
    /// `None` fails the pattern; a `Some` is opened and its payload bound —
    /// positionally out of the tuple for a multi-binding `unapply`, and out of
    /// the sequence for `unapplySeq`, which additionally has to check the
    /// LENGTH, since a fixed-arity pattern only matches a sequence of exactly
    /// that many elements.
    fn match_user_extractor(
        &mut self,
        name: &str,
        method: &str,
        elems: &[Pattern],
        vplace: Place,
        fail_jumps: &mut Vec<usize>,
    ) -> Result<(), String> {
        let seq = method == "unapplySeq";
        // A trailing `_*` in an `unapplySeq` pattern absorbs the remainder, so
        // the length test below is `>=` the FIXED arity rather than `==`, and
        // the named form binds `drop(fixed)`. This is exactly what
        // [`Self::match_seq_pattern`] does for the `case List(h, t @ _*)`
        // spelling; `match_user_extractor` did not, so the `Pattern::Rest`
        // reached [`Self::match_pattern`] as an ordinary element and reported
        // "`_*` is only valid as the last element of a sequence pattern" about
        // a `_*` that was last. `case Nz(h, rest @ _*)` is the shape.
        let (fixed, rest) = match (seq, elems.last()) {
            (true, Some(Pattern::Rest(r))) => (&elems[..elems.len() - 1], Some(r.clone())),
            _ => (elems, None),
        };
        if seq && fixed.iter().any(|p| matches!(p, Pattern::Rest(_))) {
            return Err(
                "scalars: `_*` is only valid as the last element of a sequence pattern".to_string(),
            );
        }
        // An extractor whose parameter is declared `String`, `Int`, … or a class
        // only applies to a scrutinee of that type; any other value falls
        // through to the next case rather than reaching the extractor.
        let sub = self.sub_name(name, method, 1)?;
        let declared = self
            .member_first_param_ty
            .get(&method_sub_name(name, method))
            .cloned();
        if let Some(ty) = declared {
            let base = base_type(&ty);
            if matches!(
                base.as_str(),
                "String"
                    | "Int"
                    | "Long"
                    | "Short"
                    | "Byte"
                    | "Double"
                    | "Float"
                    | "Boolean"
                    | "Char"
            ) || self.classes.contains_key(&base)
            {
                self.emit_type_test(vplace, &base, fail_jumps);
            }
        }
        // `Name.unapply(scrutinee)`.
        self.emit_load(vplace);
        let nidx = self.b.add_name(&sub);
        self.b.emit(Op::Call(nidx, 1), 0);
        self.obj_counter += 1;
        let opt = self.declare_place(&format!(" unopt_{}", self.obj_counter));
        self.emit_store(opt);
        // A `None` fails the pattern — and so does a `false` from a BOOLEAN
        // extractor, whose `unapply` answers the test itself rather than an
        // `Option` (SLS 8.1.8). Which of the two an extractor is cannot be seen
        // from here: `ObjMeta` records the method NAMES an object declares, not
        // their return types. So the distinction is drawn at run time, off the
        // value. Reading `isDefined` unconditionally is what a boolean extractor
        // used to die on, with `value isDefined is not a member of Boolean`.
        self.emit_load(opt);
        self.b.emit(Op::CallBuiltin(crate::host::EXTRACTED, 1), 0);
        fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
        // A BOOLEAN extractor binds nothing, and the test above was the whole
        // pattern — there is no payload to open, and asking for one is what
        // reported `value get is not a member of Boolean`. `case Name()` on a
        // plain `unapply` is exactly that form: Scala's `Option`-returning
        // extractors always bind at least one value.
        if !seq && elems.is_empty() {
            return Ok(());
        }
        // The payload.
        self.emit_load(opt);
        let gc = self.b.add_constant(Value::str("get".to_string()));
        self.b.emit(Op::LoadConst(gc), 0);
        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
        self.obj_counter += 1;
        let got = self.declare_place(&format!(" ungot_{}", self.obj_counter));
        self.emit_store(got);
        // `unapplySeq` binds out of a sequence, whose LENGTH has to match the
        // pattern's arity — `case P(x, y)` must not match three elements.
        if seq {
            self.emit_load(got);
            let lc = self.b.add_constant(Value::str("length".to_string()));
            self.b.emit(Op::LoadConst(lc), 0);
            self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
            self.b.emit(Op::LoadInt(fixed.len() as i64), 0);
            self.b
                .emit(if rest.is_some() { Op::NumGe } else { Op::NumEq }, 0);
            fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
        }
        // A single binding takes the payload itself; several read it
        // positionally — by index for a sequence, by `_1`.. for a tuple.
        for (i, elem) in fixed.iter().enumerate() {
            self.emit_load(got);
            if seq {
                self.b.emit(Op::LoadInt(i as i64), 0);
                self.b.emit(Op::CallBuiltin(crate::host::APPLY, 1), 0);
            } else if fixed.len() > 1 {
                let acc = self.b.add_constant(Value::str(format!("_{}", i + 1)));
                self.b.emit(Op::LoadConst(acc), 0);
                self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
            }
            self.obj_counter += 1;
            let ep = self.declare_place(&format!(" unuel_{}", self.obj_counter));
            self.emit_store(ep);
            self.match_pattern(elem, ep, fail_jumps)?;
        }
        // The named `_*`, bound to everything past the fixed elements.
        if let Some(Some(rname)) = rest {
            let dp = self.bind_accessor1(got, "drop", fixed.len() as i64, "unrest");
            let dst = self.declare_place(&rname);
            self.emit_load(dp);
            self.emit_store(dst);
        }
        Ok(())
    }

    /// Emit `SISTYPE(scrut, ty)` and push its failure branch onto `fail_jumps`.
    /// Every shape test in [`Self::match_pattern`] goes through here, so the
    /// branch is always taken BEFORE any method is dispatched on the scrutinee —
    /// that ordering is what keeps a wrong-shaped value from faulting the VM on
    /// an accessor it does not have.
    fn emit_type_test(&mut self, vplace: Place, ty: &str, fail_jumps: &mut Vec<usize>) {
        self.emit_load(vplace);
        let c = self.b.add_constant(Value::str(ty.to_string()));
        self.b.emit(Op::LoadConst(c), 0);
        self.b.emit(Op::CallBuiltin(crate::host::SISTYPE, 2), 0);
        fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
    }

    /// Call the zero-argument accessor `method` on the scrutinee and store the
    /// result in a fresh anonymous place, returning it for sub-pattern matching.
    fn bind_accessor(&mut self, vplace: Place, method: &str, tag: &str) -> Place {
        self.emit_load(vplace);
        let c = self.b.add_constant(Value::str(method.to_string()));
        self.b.emit(Op::LoadConst(c), 0);
        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
        self.obj_counter += 1;
        let p = self.declare_place(&format!(" {tag}_{}", self.obj_counter));
        self.emit_store(p);
        p
    }

    /// Call the one-argument method `method(arg)` on the scrutinee and store the
    /// result in a fresh anonymous place.
    fn bind_accessor1(&mut self, vplace: Place, method: &str, arg: i64, tag: &str) -> Place {
        self.emit_load(vplace);
        let a = self.b.add_constant(Value::int(arg));
        self.b.emit(Op::LoadConst(a), 0);
        let c = self.b.add_constant(Value::str(method.to_string()));
        self.b.emit(Op::LoadConst(c), 0);
        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 3), 0);
        self.obj_counter += 1;
        let p = self.declare_place(&format!(" {tag}_{}", self.obj_counter));
        self.emit_store(p);
        p
    }

    /// `case List(a, b) =>` / `case Seq(x, rest @ _*) =>` — a sequence pattern:
    /// a shape test on the receiver kind, then a length test (exact, or `>=` when
    /// a trailing `_*` absorbs the remainder), then positional binding through
    /// `apply(i)`. A named `_*` binds `drop(n)`.
    fn match_seq_pattern(
        &mut self,
        name: &str,
        elems: &[Pattern],
        vplace: Place,
        fail_jumps: &mut Vec<usize>,
    ) -> Result<(), String> {
        let (fixed, rest) = match elems.last() {
            Some(Pattern::Rest(r)) => (&elems[..elems.len() - 1], Some(r.clone())),
            _ => (elems, None),
        };
        if fixed.iter().any(|p| matches!(p, Pattern::Rest(_))) {
            return Err(
                "scalars: `_*` is only valid as the last element of a sequence pattern".to_string(),
            );
        }
        self.emit_type_test(vplace, name, fail_jumps);
        // Length test. `Op::NumGe` for the `_*` form, `Op::NumEq` otherwise.
        self.emit_load(vplace);
        let lc = self.b.add_constant(Value::str("length".to_string()));
        self.b.emit(Op::LoadConst(lc), 0);
        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
        let n = self.b.add_constant(Value::int(fixed.len() as i64));
        self.b.emit(Op::LoadConst(n), 0);
        self.b
            .emit(if rest.is_some() { Op::NumGe } else { Op::NumEq }, 0);
        fail_jumps.push(self.b.emit(Op::JumpIfFalse(0), 0));
        for (i, elem) in fixed.iter().enumerate() {
            let p = self.bind_accessor1(vplace, "apply", i as i64, "elt");
            self.match_pattern(elem, p, fail_jumps)?;
        }
        if let Some(Some(rname)) = rest {
            let p = self.bind_accessor1(vplace, "drop", fixed.len() as i64, "rest");
            let dst = self.declare_place(&rname);
            self.emit_load(p);
            self.emit_store(dst);
        }
        Ok(())
    }

    /// The entry object, when `this` in the code being lowered is it: see
    /// [`Self::entry_this`]. A class or object body, and a local named `this`
    /// (a lambda capture inside a class), always win.
    fn entry_receiver(&self) -> Option<String> {
        if self.current_class.is_some() || self.current_object.is_some() {
            return None;
        }
        if self
            .scope
            .as_ref()
            .is_some_and(|s| s.slots.contains_key("this"))
        {
            return None;
        }
        self.entry_this.clone()
    }

    /// Push a singleton `object`/`case object` value (e.g. `None`) — a zero-field
    /// host-heap record tagged with the object's name.
    fn materialize_object(&mut self, name: &str) -> Result<(), String> {
        let is_case = match self.objects.get(name) {
            Some(meta) => meta.is_case,
            None => return Err(format!("scalars: not found: value {name}")),
        };
        self.emit_object_guard(name);
        self.emit_singleton(name, is_case);
        Ok(())
    }

    /// Push the record standing for the singleton `name` (rendered as its bare
    /// name, `getClass` answering `name$`).
    fn emit_singleton(&mut self, name: &str, is_case: bool) {
        let cn = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(cn), 0);
        let csv = self.b.add_constant(Value::str(String::new()));
        self.b.emit(Op::LoadConst(csv), 0);
        self.b
            .emit(if is_case { Op::LoadTrue } else { Op::LoadFalse }, 0);
        // A singleton object — render as its bare name.
        self.b.emit(Op::LoadTrue, 0);
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_NEW, 4), 0);
    }

    /// Read a bare identifier. Resolution order: function-local slot, enclosing
    /// class field (`this.field`) or sibling method, enclosing object `val`/method,
    /// singleton object value, zero-arg `def` (paren-less call), then global.
    /// A `case class`'s synthesized factory as a function value:
    /// `(a0, …) => C(a0, …)`, which is what a bare `C` and `C.apply` denote.
    fn case_factory_value(&mut self, class: &str) -> Result<(), String> {
        let arity = self.classes[class].arity;
        let params: Vec<String> = (0..arity).map(|i| format!("$eta{i}")).collect();
        let call = Expr::Call {
            name: class.to_string(),
            args: params.iter().map(|p| Expr::Var(p.clone())).collect(),
            line: 0,
        };
        self.lambda(&params, &call, false)
    }

    fn var_ref(&mut self, name: &str) -> Result<(), String> {
        // A `lazy val`'s place holds a CELL whose contents start as a thunk, so
        // a read is a force rather than a load — see
        // [`crate::host::LAZY_FORCE`]. Answered before every other shape
        // because the binding may live in a frame slot or, at the top level of
        // an `extends App` body, in a program global; the force is the same
        // either way.
        if self.lazies.contains(name) {
            let place = self.resolve_place(name);
            self.emit_load(place);
            self.b.emit(Op::CallBuiltin(crate::host::LAZY_FORCE, 1), 0);
            return Ok(());
        }
        let is_local = self
            .scope
            .as_ref()
            .is_some_and(|s| s.slots.contains_key(name));
        if is_local {
            let place = self.resolve_place(name);
            self.emit_load(place);
            // A boxed `var` keeps its value in a heap cell (see [`boxed_vars`]).
            if self.is_boxed(name) {
                self.b.emit(Op::CallBuiltin(crate::host::CELL_GET, 1), 0);
            }
            // A by-name parameter's slot holds the caller's thunk, not a value.
            // Forcing it HERE — at the use, not at the call — is the whole point:
            // the argument runs once per read and not at all if never read.
            if self.by_name.contains(name) {
                if let Some(givens) = self.context_givens(name)? {
                    for g in &givens {
                        self.expr(g)?;
                    }
                    self.b
                        .emit(Op::CallBuiltin(crate::host::APPLY, givens.len() as u8), 0);
                    return Ok(());
                }
                // `APPLY`'s operand count excludes the callee itself, so a
                // zero-argument force is `APPLY, 0`.
                self.b.emit(Op::CallBuiltin(crate::host::APPLY, 0), 0);
            }
            return Ok(());
        }
        // Inside a class method: a bare field is `this.field`; a bare sibling
        // (zero-arg) method is `this.m`.
        if let Some((cname, fields)) = self.current_class.clone() {
            if fields.contains(name) {
                self.emit_field_get_this(name);
                return Ok(());
            }
            if self.class_defines_method(&cname, name) {
                if let Some(n) = self.method_value_arity(&cname, name) {
                    return self.method_as_function(name, n);
                }
                // Virtual: a subtype may override this member, so the receiver's
                // runtime tag decides (the single-implementation case collapses
                // back to a direct call in `dispatch_instance_method`).
                let targets = self.method_index.get(name).cloned().unwrap_or_default();
                return self.dispatch_instance_method(
                    &Expr::Var("this".to_string()),
                    name,
                    &[],
                    &targets,
                    0,
                );
            }
            // `getClass` is a member of every instance, so a bare one inside a
            // method is `this.getClass` (`s"${getClass.getSimpleName}"`).
            if name == "getClass" {
                return self.emit_smethod(&Expr::Var("this".to_string()), name, &[], 0);
            }
        }
        // Inside an object method / val-init: a bare `val` is the `Name.val`
        // global; a bare (zero-arg) method is `Name$method`.
        if let Some(obj) = self.current_object.clone() {
            if let Some(meta) = self.objects.get(&obj) {
                if meta.vals.contains(name) {
                    let g = self.b.add_name(&object_field_global(&obj, name));
                    self.b.emit(Op::GetVar(g), 0);
                    return Ok(());
                }
                if meta.methods.contains(name) {
                    if let Some(n) = self.method_value_arity(&obj, name) {
                        return self.method_as_function(name, n);
                    }
                    let sub = self.sub_name(&obj, name, 0)?;
                    let nidx = self.b.add_name(&sub);
                    self.b.emit(Op::Call(nidx, 0), 0);
                    return Ok(());
                }
            }
            // `this` in a singleton's method is the singleton. An object method
            // has no receiver slot — it is dispatched statically — so without
            // this a trait method inherited into a `case object` read `this` as
            // an unbound name: `def me = this` answered `null`, and `this == Red`
            // was false on `Red` itself.
            if name == "this" {
                return self.materialize_object(&obj);
            }
            // A bare `getClass` in a singleton's body is the singleton's own
            // class (`Name$`), as `this.getClass` is.
            if name == "getClass" {
                return self.emit_smethod(&Expr::Var("this".to_string()), name, &[], 0);
            }
        }
        // The entry object's own body and helper `def`s: `this` is the entry
        // singleton, so `getClass` there answers `Main$`.
        if let Some(entry) = self.entry_receiver() {
            if name == "this" {
                self.emit_singleton(&entry, false);
                return Ok(());
            }
            if name == "getClass" {
                return self.emit_smethod(&Expr::Var("this".to_string()), name, &[], 0);
            }
        }
        // Outside every class, object and entry object — a top-level `def`, an
        // `@main` body, a lambda inside either — a bare `getClass` is
        // `Predef.getClass` (see [`crate::host::PREDEF_CLASS_KEY`]).
        if name == "getClass" && self.current_class.is_none() && self.current_object.is_none() {
            let key = self
                .b
                .add_constant(Value::str(crate::host::PREDEF_CLASS_KEY.to_string()));
            self.b.emit(Op::LoadConst(key), 0);
            self.b.emit(Op::LoadInt(0), 0);
            self.b.emit(Op::CallBuiltin(crate::host::CLASS_OF, 2), 0);
            return Ok(());
        }
        // A bare `toString` / `hashCode` inside a class or object body is the
        // receiver's own — `this.toString` — which Scala resolves as an
        // inherited member of `Any`. Nothing above binds either name, so it
        // read as an unbound global and rendered `null`.
        if matches!(name, "toString" | "hashCode")
            && (self.current_class.is_some() || self.current_object.is_some())
        {
            return self.method(&Expr::Var("this".to_string()), name, &[], 0);
        }
        // `Nil` — the empty `List`.
        if name == "Nil" {
            self.b.emit(Op::CallBuiltin(crate::host::MAKE_LIST, 0), 0);
            return Ok(());
        }
        // `Predef.identity` as a function value — `xs.map(identity)`,
        // `e.fold(identity, _.toString)`. A user `def identity` is a
        // `func_arity` entry and is answered below instead.
        if name == "identity" && !self.func_arity.contains_key(name) {
            let x = Expr::Var("$identity".to_string());
            return self.lambda(&["$identity".to_string()], &x, false);
        }
        // A bare reference to a singleton object (e.g. `None`) materializes it.
        if self.objects.contains_key(name) {
            return self.materialize_object(name);
        }
        // A class name used as a value is its companion object.
        if let Some(obj) = self.companions.get(name).cloned() {
            return self.materialize_object(&obj);
        }
        // A `case class` with no explicit companion, used as a value: the
        // synthesized companion is a `FunctionN`, so `xs.map(Pt)` and
        // `val mk = Pt` are the constructor as a function.
        if self
            .classes
            .get(name)
            .is_some_and(|m| m.is_case && m.arity > 0)
        {
            return self.case_factory_value(name);
        }
        // A bare reference to a `def`. A zero-parameter `def` is a paren-less
        // call; a `def` with parameters used as a value is eta-expanded to a
        // closure (`fib` ⇒ `x => fib(x)`), so `List(…).map(fib)` works.
        if let Some(&arity) = self.func_arity.get(name) {
            if arity == 0 {
                let nidx = self.b.add_name(name);
                self.b.emit(Op::Call(nidx, 0), 0);
                return Ok(());
            }
            if let Some(e) = self.implicit_ambiguity(name, &[], 0) {
                return Err(e);
            }
            // `def h(implicit m: Int)` written bare is a complete CALL, not a
            // function value: its only clause is supplied rather than written,
            // so there is nothing left for an eta-expansion to abstract over.
            if self
                .implicit_args(name, &[])
                .is_some_and(|filled| filled.len() == arity)
            {
                return self.call(name, &[], 0);
            }
            let params: Vec<String> = (0..arity).map(|i| format!("$eta{i}")).collect();
            let call = Expr::Call {
                name: name.to_string(),
                args: params.iter().map(|p| Expr::Var(p.clone())).collect(),
                line: 0,
            };
            return self.lambda(&params, &call, false);
        }
        // `Ordering[T]` used as a VALUE — `xs.sorted(Ordering[Money])`. The
        // parser erases the type application, so what reaches here is the bare
        // name; it denotes the natural ordering for `T`, and the element type it
        // differs by is a typing concern the runtime does not have. Placed after
        // every user binding above so a program with its own `Ordering` still
        // wins.
        if name == "Ordering" {
            self.b
                .emit(Op::CallBuiltin(crate::host::MAKE_ORDERING, 0), 0);
            return Ok(());
        }
        // The `Random` companion used as a value: `Random.nextInt(10)`,
        // `Random.shuffle(xs)`. It is the one process-wide generator.
        if name == "Random" {
            self.b
                .emit(Op::CallBuiltin(crate::host::RANDOM_GLOBAL, 0), 0);
            return Ok(());
        }
        // An `import`'s named selector — see [`Compiler::imported`]. Placed
        // after every binding so a definition shadows the import, and before the
        // global fallback so an imported name is not read as an unbound one,
        // which answers `null` rather than failing.
        if let Some(q) = self.imported(name, &[], 0) {
            return self.expr(&q);
        }
        let place = self.resolve_place(name);
        self.emit_load(place);
        Ok(())
    }

    /// The sibling method `name` used as a value: `(a, b) => name(a, b)`.
    fn method_as_function(&mut self, name: &str, arity: usize) -> Result<(), String> {
        let params: Vec<String> = (0..arity).map(|i| format!("$eta{i}")).collect();
        let call = Expr::Call {
            name: name.to_string(),
            args: params.iter().cloned().map(Expr::Var).collect(),
            line: 0,
        };
        self.lambda(&params, &call, false)
    }

    /// `e` with an implicit conversion applied, when one is needed to reach the
    /// declared type `to`.
    ///
    /// Needed means all of: the target type is known, the value's static type
    /// is known and is NOT already the target, and a conversion between exactly
    /// those two is in scope. Every one of those is required — an unknown
    /// static type must not be converted, because a wrong conversion is a wrong
    /// VALUE rather than an error.
    fn converted(&self, e: &Expr, to: Option<&str>) -> Option<Expr> {
        // An `Int` CONSTANT in range narrows to a declared `Char` (`val c: Char =
        // 66` is `B`), as Scala's constant typing does; a non-constant does not
        // compile there.
        if let (Some("Char"), Expr::Int(n)) = (to.map(str::trim), e) {
            if let Some(c) = u32::try_from(*n)
                .ok()
                .filter(|c| *c <= 0xFFFF)
                .and_then(char::from_u32)
            {
                return Some(Expr::Char(c));
            }
        }
        if let Some(w) = to.and_then(|t| self.widened(e, t).or_else(|| self.numeric_widened(e, t)))
        {
            return Some(w);
        }
        // Predef's `wrapString`: a `String` where a `Seq[Char]` is expected is
        // the `WrappedString` view, so `val s: Seq[Char] = "hi"; s.map(f)`
        // builds a `Vector` rather than a `String`.
        let seq_like = to.map(base_type).is_some_and(|t| {
            matches!(
                t.rsplit('.').next().unwrap_or(""),
                "Seq" | "IndexedSeq" | "Iterable" | "IterableOnce"
            )
        });
        if seq_like && self.static_type_name(e).as_deref() == Some("String") {
            return Some(Expr::Method {
                recv: Box::new(e.clone()),
                name: "toSeq".to_string(),
                args: Vec::new(),
                line: 0,
            });
        }
        if self.conversions.is_empty() {
            return None;
        }
        let to = base_type(to?);
        let from = normalize_type(&self.static_type_name(e)?);
        if from == to {
            return None;
        }
        let c = self
            .conversions
            .iter()
            .find(|c| base_type(&normalize_type(&c.from)) == from && base_type(&c.to) == to)?;
        Some(if c.is_value {
            Expr::Method {
                recv: Box::new(Expr::Var(c.via.clone())),
                name: "apply".to_string(),
                args: vec![e.clone()],
                line: 0,
            }
        } else {
            let args = vec![e.clone()];
            match c.via.split_once('.') {
                Some((owner, name)) => Expr::Method {
                    recv: Box::new(Expr::Var(owner.to_string())),
                    name: name.to_string(),
                    args,
                    line: 0,
                },
                None => Expr::Call {
                    name: c.via.clone(),
                    args,
                    line: 0,
                },
            }
        })
    }

    /// `e` widened to the numeric type its position declares, where the value
    /// alone would not show it: a `Char` reaching an `Int` or `Long` is its
    /// code, a function literal's result widens as its declared result type
    /// says, and a sequence literal's elements each widen to the element type.
    fn numeric_widened(&self, e: &Expr, to: &str) -> Option<Expr> {
        let to = to.trim();
        match e {
            Expr::Lambda { .. } => {
                let (_, result) = function_parts(to)?;
                let literal = expect(e.clone(), to);
                is_wide(result).then(|| typed_literal(&literal, Some(to)))
            }
            Expr::Collection { ctor, elems, targs } if SEQ_CTORS.contains(&ctor.as_str()) => {
                let elem = type_arg_of(to).filter(|t| matches!(t.as_str(), "Int" | "Long"))?;
                let widened: Vec<_> = elems
                    .iter()
                    .map(|x| self.numeric_widened(x, &elem))
                    .collect();
                if widened.iter().all(Option::is_none) {
                    return None;
                }
                let elems = elems.iter().zip(widened);
                Some(Expr::Collection {
                    targs: targs.clone(),
                    ctor: ctor.clone(),
                    elems: elems.map(|(x, w)| w.unwrap_or_else(|| x.clone())).collect(),
                })
            }
            _ if matches!(to, "Int" | "Long")
                && self.static_type_name(e).as_deref() == Some("Char") =>
            {
                Some(Expr::Method {
                    recv: Box::new(e.clone()),
                    name: "toInt".to_string(),
                    args: Vec::new(),
                    line: 0,
                })
            }
            _ => None,
        }
    }

    /// The `LazyList` a factory call builds, as the synthetic constructor call
    /// `Iterator.from(n[, step])`, `Iterator.continually(v)` and
    /// `Iterator.iterate(seed)(f)` — the unbounded iterators: the `LazyList`
    /// machinery under `it:`-prefixed factory tags, which mark the result as an
    /// iterator (it renders `<iterator>` and answers `next`/`hasNext`).
    fn iterator_factory(&self, recv: &Expr, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
        let is_iterator = |e: &Expr| matches!(e, Expr::Var(n) if n == "Iterator");
        let mk = |tag: &str, mut a: Vec<Expr>| {
            a.push(Expr::Str(format!("it:{tag}")));
            Some(Expr::Call {
                name: LAZYLIST_CALL.to_string(),
                args: a,
                line,
            })
        };
        if name == "apply" && args.len() == 1 {
            if let Expr::Method {
                recv: inner,
                name: m,
                args: first,
                ..
            } = recv
            {
                if m == "iterate" && first.len() == 1 && is_iterator(inner) {
                    return mk(
                        "iterate",
                        vec![first[0].clone(), self.typed_step(&first[0], &args[0])],
                    );
                }
                if m == "unfold" && first.len() == 1 && is_iterator(inner) {
                    return mk("unfold", vec![first[0].clone(), args[0].clone()]);
                }
            }
        }
        if !is_iterator(recv) {
            return None;
        }
        match (name, args.len()) {
            ("iterate", 2) => mk(
                "iterate",
                vec![args[0].clone(), self.typed_step(&args[0], &args[1])],
            ),
            ("from", 1) => mk("from", vec![args[0].clone()]),
            ("unfold", 2) => mk("unfold", vec![args[0].clone(), args[1].clone()]),
            ("from", 2) => mk("from", vec![args[0].clone(), args[1].clone()]),
            ("continually", 1) => mk("continually", vec![args[0].clone()]),
            _ => None,
        }
    }

    /// [`LAZYLIST_CALL`] — `LazyList.from(1)`, `.iterate(seed)(f)`,
    /// `.continually(v)`, `.empty`. `None` for anything else.
    ///
    /// The tag rides as a trailing `String` argument, which is what the builtin
    /// reads to pick the rule.
    fn lazylist_factory(&self, recv: &Expr, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
        // The deprecated `Stream` is the same machinery under the `st:` tag,
        // which also makes it print as `Stream(…)` with its head evaluated.
        let is_stream = match recv {
            Expr::Var(n) => n == "Stream",
            Expr::Method { recv: inner, .. } => {
                matches!(inner.as_ref(), Expr::Var(n) if n == "Stream")
            }
            _ => false,
        };
        let mk = |tag: &str, mut a: Vec<Expr>| {
            let tag = if is_stream {
                format!("st:{tag}")
            } else {
                tag.to_string()
            };
            a.push(Expr::Str(tag));
            Some(Expr::Call {
                name: LAZYLIST_CALL.to_string(),
                args: a,
                line,
            })
        };
        // The curried second clause of `iterate`.
        if name == "apply" && args.len() == 1 {
            if let Expr::Method {
                recv: inner,
                name: m,
                args: first,
                ..
            } = recv
            {
                if m == "iterate" && first.len() == 1 && is_lazylist_companion(inner) {
                    return mk(
                        "iterate",
                        vec![first[0].clone(), self.typed_step(&first[0], &args[0])],
                    );
                }
                if m == "unfold" && first.len() == 1 && is_lazylist_companion(inner) {
                    return mk("unfold", vec![first[0].clone(), args[0].clone()]);
                }
            }
        }
        if !is_lazylist_companion(recv) {
            return None;
        }
        match (name, args.len()) {
            // The parser merges a curried call's clauses, so `iterate(1)(f)`
            // arrives as one call of two arguments.
            ("iterate", 2) => mk(
                "iterate",
                vec![args[0].clone(), self.typed_step(&args[0], &args[1])],
            ),
            ("from", 1) => mk("from", vec![args[0].clone()]),
            ("unfold", 2) => mk("unfold", vec![args[0].clone(), args[1].clone()]),
            ("from", 2) => mk("from", vec![args[0].clone(), args[1].clone()]),
            ("continually", 1) => mk("continually", vec![args[0].clone()]),
            ("empty", 0) => mk("empty", Vec::new()),
            ("range", 2) => mk("range", vec![args[0].clone(), args[1].clone()]),
            ("range", 3) => mk(
                "range",
                vec![args[0].clone(), args[1].clone(), args[2].clone()],
            ),
            ("tabulate", 2) => mk("tabulate", vec![args[0].clone(), args[1].clone()]),
            ("fill", 2) => mk("fill", vec![args[0].clone(), args[1].clone()]),
            ("apply", _) => mk("empty", args.to_vec()),
            _ => None,
        }
    }

    /// The hoisted function an `extension` call selects, or `None` when no
    /// extension applies.
    ///
    /// Selection is by the receiver's STATIC type — `3.name` and `"q".name`
    /// choose different bodies — so a receiver this frontend cannot name a type
    /// for selects nothing, and the call takes its ordinary path.
    ///
    /// A user class that declares the name keeps it: the reference warns that
    /// such an extension is never selected. The same rule for a PRIMITIVE
    /// receiver whose name collides with a real stdlib method is not enforced
    /// — the stdlib is dispatched at run time here, so there is no compile-time
    /// list to consult, and an extension that shadows one wins where Scala
    /// would have ignored it (see `BUGS.md`).
    fn extension_for(&self, recv: &Expr, name: &str) -> Option<String> {
        if self.extensions.is_empty() {
            return None;
        }
        let full = self.static_type_name(recv)?;
        let ty = base_type(&full);
        // Whether a library collection has the member is known at run time (see
        // [`Compiler::extension_by_runtime_type`]).
        if full.contains('[') && !self.classes.contains_key(&ty) {
            return None;
        }
        // A real member wins over an extension — a user class's, or one of the
        // receiver class's own (`String.length`, `Int.toLong`; not the
        // `StringOps`/`RichInt` enrichments, which an extension shadows).
        if self
            .classes
            .get(&ty)
            .is_some_and(|m| m.responds.contains(name))
            || crate::host::own_member_of(&ty, name) == Some(true)
        {
            return None;
        }
        self.extensions
            .iter()
            .find(|(rt, m, _)| m == name && base_type(rt) == ty)
            .map(|(_, _, f)| f.clone())
    }

    /// The type-class instances whose MEMBER extension `name` a receiver of
    /// unknown static type may select, each with the runtime type that selects
    /// it. A body's own `using` instance comes first and takes any receiver.
    fn instance_extensions(&self, name: &str) -> Vec<(String, ExtensionTarget)> {
        let mut out = Vec::new();
        for ext in self.member_extensions.iter().filter(|e| e.name == name) {
            if let Some((this, own)) = self.enclosing_declaration(ext) {
                let recv = base_type(&own.recv_ty);
                if !own.tparams.contains(&recv) && !own.owner_tparams.contains(&recv) {
                    out.push((recv, ExtensionTarget::Instance(this)));
                }
            }
            for (i, (given, ty)) in self.implicits.iter().enumerate().rev() {
                let Some(args) = self.instance_type_args(ty, &ext.owner) else {
                    continue;
                };
                let subst: Vec<(String, String)> =
                    ext.owner_tparams.iter().cloned().zip(args).collect();
                let recv = base_type(&substitute_type(&ext.recv_ty, &subst));
                let local = i >= self.implicits.outermost().len();
                let any = local || ext.tparams.contains(&recv);
                let test = if any { "Any".to_string() } else { recv };
                let target = ExtensionTarget::Instance(implicit_ref(given, 0));
                out.push((test, target));
                if local {
                    return out;
                }
            }
            // `given [S]: Monad[State[S]]` needs no instance, so one serves
            // whatever its type parameters stand for.
            for given in self.cond_givens.iter().filter(|g| g.needs.is_empty()) {
                let Some(args) = self.instance_type_args(&given.result, &ext.owner) else {
                    continue;
                };
                let subst: Vec<(String, String)> =
                    ext.owner_tparams.iter().cloned().zip(args).collect();
                let recv = base_type(&substitute_type(&ext.recv_ty, &subst));
                let test = match given.tparams.contains(&recv) || ext.tparams.contains(&recv) {
                    true => "Any".to_string(),
                    false => recv,
                };
                out.push((
                    test,
                    ExtensionTarget::Instance(given_instance(given, Vec::new(), 0)),
                ));
            }
        }
        out
    }

    /// The type arguments `ty` gives the class `owner`, when it names `owner`
    /// or a class extending it.
    fn instance_type_args(&self, ty: &str, owner: &str) -> Option<Vec<String>> {
        let ty = normalize_type(ty);
        let ty = match base_type(&ty) == owner {
            true => ty,
            false => self.as_supertype(&ty, owner)?,
        };
        let args = ty.split_once('[').map(|(_, a)| a.strip_suffix(']'));
        Some(match args.flatten() {
            Some(args) => split_type_args(args)
                .into_iter()
                .map(str::to_string)
                .collect(),
            None => Vec::new(),
        })
    }

    /// `recv.name(args)` where `name` is an extension method that is a MEMBER
    /// of a type class (see [`MemberExtension`]): the call `inst.name(recv,
    /// args)` on the instance in the implicit scope for the receiver's static
    /// type, or on `this` inside the type class and its instances. `None` when
    /// the receiver has the member itself, or no instance is found.
    fn typeclass_extension(
        &self,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Option<Expr> {
        if !self.member_extensions.iter().any(|e| e.name == name) || self.is_instance(recv, name) {
            return None;
        }
        let ty = self.static_type_name(recv).map(|t| normalize_type(&t));
        if let Some(t) = &ty {
            let base = base_type(t);
            let member = self
                .classes
                .get(&base)
                .is_some_and(|m| m.responds.contains(name))
                || crate::host::own_member_of(&base, name) == Some(true);
            if member {
                return None;
            }
        }
        let on = |instance: Expr| {
            let mut full = vec![recv.clone()];
            full.extend_from_slice(args);
            Some(Expr::Method {
                recv: Box::new(instance),
                name: name.to_string(),
                args: full,
                line,
            })
        };
        for ext in self.member_extensions.iter().filter(|e| e.name == name) {
            if let Some(this) = self.enclosing_instance(ext, ty.as_deref()) {
                return on(this);
            }
            let Some(t) = &ty else { continue };
            let vars: Vec<String> = ext
                .owner_tparams
                .iter()
                .chain(&ext.tparams)
                .cloned()
                .collect();
            let recv_ty = normalize_type(&ext.recv_ty);
            let mut subst = Vec::new();
            // A class whose type arguments could not be named still names the
            // constructor (`Id` for the `F` of `F[A]`).
            if !unify_type(&recv_ty, t, &vars, &mut subst)
                && !unify_type(&base_type(&recv_ty), t, &vars, &mut subst)
            {
                continue;
            }
            let wanted = match ext.owner_tparams.as_slice() {
                [] => ext.owner.clone(),
                tps => substitute_type(&format!("{}[{}]", ext.owner, tps.join(",")), &subst),
            };
            if let Ok(instance) = self.resolve_implicit(&wanted, line) {
                return on(instance);
            }
        }
        None
    }

    /// Whether `recv` is itself an instance of a type class declaring the
    /// extension `name`, so that `recv.name(x)` is the method it already spells.
    fn is_instance(&self, recv: &Expr, name: &str) -> bool {
        let declares = |ty: &str| self.declares_extension(ty, name);
        let given = match recv {
            Expr::Var(this) if this == "this" => {
                return self
                    .current_class
                    .as_ref()
                    .is_some_and(|(c, _)| self.extends_any(c, name));
            }
            Expr::New { name: class, .. } | Expr::Call { name: class, .. } => {
                return self
                    .cond_givens
                    .iter()
                    .any(|g| g.name == *class && declares(&g.result));
            }
            Expr::Var(n) if self.objects.contains_key(n) => {
                return self.objects[n].methods.contains(name);
            }
            Expr::Var(n) => n.clone(),
            Expr::Method { recv, name, .. } => match recv.as_ref() {
                Expr::Var(o) => format!("{o}.{name}"),
                _ => return false,
            },
            _ => return false,
        };
        self.implicits
            .iter()
            .any(|(n, ty)| *n == given && declares(ty))
    }

    /// Whether an instance of type `ty` declares the extension `name`.
    fn declares_extension(&self, ty: &str, name: &str) -> bool {
        self.member_extensions
            .iter()
            .any(|e| e.name == name && self.instance_type_args(ty, &e.owner).is_some())
    }

    /// Whether `class` is, or extends, a type declaring the extension `name`.
    fn extends_any(&self, class: &str, name: &str) -> bool {
        self.member_extensions.iter().any(|e| {
            e.name == name
                && (e.owner == class
                    || self
                        .classes
                        .get(class)
                        .is_some_and(|m| m.supers.contains(&e.owner)))
        })
    }

    /// `this`, when the body being compiled belongs to `ext`'s type class or an
    /// instance of it and a receiver of static type `ty` is one its own
    /// extension takes. An unknown receiver type is taken for it unless the body
    /// has a `using` instance that would supply the method instead.
    fn enclosing_instance(&self, ext: &MemberExtension, ty: Option<&str>) -> Option<Expr> {
        let (this, own) = self.enclosing_declaration(ext)?;
        let takes = match ty {
            Some(t) => {
                let recv = normalize_type(&own.recv_ty);
                unify_type(&recv, t, &own.tparams, &mut Vec::new())
            }
            None => !self
                .implicits
                .nested()
                .iter()
                .any(|(_, t)| self.declares_extension(t, &ext.name)),
        };
        takes.then_some(this)
    }

    /// The instance whose body is being compiled, when it is one of `ext`'s type
    /// class, and the extension as it declares it: its own redeclaration, or the
    /// type class's.
    fn enclosing_declaration<'a>(
        &'a self,
        ext: &'a MemberExtension,
    ) -> Option<(Expr, &'a MemberExtension)> {
        let (this, class, supers) = match (&self.current_class, &self.current_object) {
            (Some((c, _)), _) => ("this", c, &self.classes.get(c)?.supers),
            (None, Some(o)) => (o.as_str(), o, &self.objects.get(o)?.supers),
            _ => return None,
        };
        if *class != ext.owner && !supers.contains(&ext.owner) {
            return None;
        }
        let own = self
            .member_extensions
            .iter()
            .find(|e| e.owner == *class && e.name == ext.name)
            .unwrap_or(ext);
        Some((Expr::Var(this.to_string()), own))
    }

    /// An extension call whose receiver's static type this frontend cannot name
    /// exactly — `xs.tot` on a `val xs = List(…)`, `(1, 2).swapped`, or any
    /// receiver of a GENERIC extension (`extension [A](a: A)`, registered under
    /// `Any`). Selected by a runtime type test of the receiver against each
    /// candidate's declared receiver type, in declaration order; with no
    /// candidate matching, the call is the ordinary member call it was. A real
    /// member of the receiver is tried FIRST and wins when it exists
    /// (`xs.size` stays `List.size` under an `extension (xs: List[Int]) def
    /// size`), because Scala resolves members before extensions.
    ///
    /// The runtime type is a subtype of the static one, so a candidate the test
    /// accepts is one Scala's static resolution would accept too. Declined
    /// whenever a user class or object declares a member of the same name,
    /// since that member wins over any extension and the receiver may be one.
    fn extension_by_runtime_type(
        &mut self,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Option<Expr> {
        let mut candidates: Vec<(String, ExtensionTarget)> = self
            .extensions
            .iter()
            .filter(|(_, m, _)| m == name)
            .map(|(rt, _, f)| (rt.clone(), ExtensionTarget::Def(f.clone())))
            .collect();
        candidates.extend(self.instance_extensions(name));
        // The fallback member call this builds re-enters here with the
        // temporary as its receiver, and must stay a member call.
        let reentry = matches!(recv, Expr::Var(v) if v.starts_with(" ext_recv_"));
        if candidates.is_empty()
            || reentry
            || self.is_instance(recv, name)
            || self.classes.iter().any(|(n, c)| {
                !self.implicit_classes.contains(n)
                    && c.responds.contains(name)
                    && !self.extends_any(n, name)
            })
            || self.objects.iter().any(|(n, o)| {
                o.methods.contains(name)
                    && !self.extends_any(n, name)
                    && !o.supers.iter().any(|s| self.extends_any(s, name))
            })
        {
            return None;
        }
        self.ext_counter += 1;
        let tmp = format!(" ext_recv_{}", self.ext_counter);
        let r = Expr::Var(tmp.clone());
        let local = |name: String, init: Expr| Stmt {
            line,
            kind: StmtKind::Local {
                is_val: true,
                is_lazy: false,
                ty: None,
                name,
                init: Some(init),
            },
        };
        let mut stmts = vec![local(tmp.clone(), recv.clone())];
        // A real MEMBER of the receiver wins over every extension, so the member
        // is tried first and the extension chain runs only when the receiver
        // has none. The arguments may then be evaluated twice — once for the
        // probe, once for the extension — which is harmless when they are
        // side-effect free and is avoided by binding them once otherwise. A
        // candidate that takes an argument BY NAME cannot be given a bound
        // value, so there member existence is decided from the receiver's CLASS
        // (`HAS_MEMBER`) and the arguments are evaluated only by the call taken.
        let by_name = candidates.iter().any(|(_, target)| {
            let ExtensionTarget::Def(f) = target else {
                return false;
            };
            self.func_sig
                .get(f)
                .is_some_and(|(_, sig, _)| sig.iter().skip(1).any(|p| p.by_name))
        });
        let pure = args.iter().all(side_effect_free);
        let probe = pure || !by_name;
        let args: Vec<Expr> = if pure || by_name {
            args.to_vec()
        } else {
            args.iter()
                .enumerate()
                .map(|(i, a)| {
                    let t = format!("{tmp}_a{i}");
                    stmts.push(local(t.clone(), a.clone()));
                    Expr::Var(t)
                })
                .collect()
        };
        let member = Expr::Method {
            recv: Box::new(r.clone()),
            name: name.to_string(),
            args: args.clone(),
            line,
        };
        let chain = self.extension_chain(&candidates, (recv, &r), name, &args, member);
        if !probe {
            let member = Expr::Method {
                recv: Box::new(r.clone()),
                name: name.to_string(),
                args: args.clone(),
                line,
            };
            stmts.push(Stmt {
                line,
                kind: StmtKind::Expr(Expr::If {
                    cond: Box::new(Expr::Call {
                        name: MEMBER_HAS_CALL.to_string(),
                        args: vec![r.clone(), Expr::Str(name.to_string())],
                        line,
                    }),
                    then: Box::new(member),
                    els: Some(Box::new(chain)),
                }),
            });
            return Some(Expr::Block(stmts));
        }
        let got = format!("{tmp}_m");
        let mut soft = vec![r.clone(), Expr::Str(name.to_string())];
        soft.extend(args.iter().cloned());
        stmts.push(local(
            got.clone(),
            Expr::Call {
                name: MEMBER_SOFT_CALL.to_string(),
                args: soft,
                line,
            },
        ));
        stmts.push(Stmt {
            line,
            kind: StmtKind::Expr(Expr::If {
                cond: Box::new(Expr::Call {
                    name: MEMBER_MISSED_CALL.to_string(),
                    args: Vec::new(),
                    line,
                }),
                then: Box::new(chain),
                els: Some(Box::new(Expr::Var(got))),
            }),
        });
        Some(Expr::Block(stmts))
    }

    /// The candidate whose receiver type `bound` is an instance of at run time,
    /// applied to it; `otherwise` when none is. `written` is the receiver as the
    /// program spells it, which `bound` holds the value of.
    fn extension_chain(
        &self,
        candidates: &[(String, ExtensionTarget)],
        (written, bound): (&Expr, &Expr),
        name: &str,
        args: &[Expr],
        otherwise: Expr,
    ) -> Expr {
        let line = 0;
        candidates
            .iter()
            .rev()
            .fold(otherwise, |els, (rt, target)| {
                let mut full = vec![bound.clone()];
                full.extend_from_slice(args);
                let call = match target {
                    ExtensionTarget::Def(f) => {
                        // The implicit clause is resolved against the receiver as
                        // written, whose static type the temporary does not carry.
                        let written: Vec<Expr> =
                            std::iter::once(written).chain(args).cloned().collect();
                        if let Some(filled) = self.implicit_args(f, &written) {
                            full.extend_from_slice(&filled[written.len()..]);
                        }
                        Expr::Call {
                            name: f.clone(),
                            args: full,
                            line,
                        }
                    }
                    ExtensionTarget::Instance(instance) => Expr::Method {
                        recv: Box::new(instance.clone()),
                        name: name.to_string(),
                        args: full,
                        line,
                    },
                };
                if rt == "Any" {
                    return call;
                }
                Expr::If {
                    cond: Box::new(is_instance_of(bound, rt)),
                    then: Box::new(call),
                    els: Some(Box::new(els)),
                }
            })
    }

    /// `a + b` where `+` is an extension method: the call on the extension (or
    /// the type-class instance) `a`'s static type selects, or a run-time choice
    /// among them when that type is unknown (`vs.reduce(_ + _)`). `None` when no
    /// extension of the name could apply.
    fn extension_operator(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr) -> Option<Expr> {
        let sym = user_operator_name(op);
        let declared = self.extensions.iter().any(|(_, m, _)| m == sym)
            || self.member_extensions.iter().any(|e| e.name == sym);
        // The temporaries an operator already dispatched on is re-lowered over.
        let settled =
            matches!(lhs, Expr::Var(n) if n.starts_with(" uop_") || n.starts_with(" ext_"));
        if sym.is_empty() || !declared || settled || self.num_ty(lhs) != NumTy::Unknown {
            return None;
        }
        let static_ty = self.static_type_name(lhs);
        if static_ty.is_some() {
            if let Some(e) = self.typeclass_extension(lhs, sym, std::slice::from_ref(rhs), 0) {
                return Some(e);
            }
            if let Some(f) = self.extension_for(lhs, sym) {
                return Some(Expr::Call {
                    name: f,
                    args: vec![lhs.clone(), rhs.clone()],
                    line: 0,
                });
            }
        }
        let own = static_ty.as_deref().map(base_type).is_some_and(|t| {
            crate::host::own_member_of(&t, sym) == Some(true)
                || self
                    .classes
                    .get(&t)
                    .is_some_and(|m| m.responds.contains(sym))
        });
        if own || yields_strings(lhs) {
            return None;
        }
        let mut candidates: Vec<(String, ExtensionTarget)> = self
            .extensions
            .iter()
            .filter(|(_, m, _)| m == sym)
            .map(|(rt, _, f)| (rt.clone(), ExtensionTarget::Def(f.clone())))
            .collect();
        candidates.extend(self.instance_extensions(sym));
        if let Some(this) = self.enclosing_declarer(sym) {
            candidates.push(("Any".to_string(), ExtensionTarget::Instance(this)));
        }
        // A member wins over an extension.
        candidates.retain(|(rt, _)| {
            let own = self
                .classes
                .get(rt)
                .is_some_and(|m| m.responds.contains(sym));
            !own && crate::host::own_member_of(rt, sym) != Some(true)
        });
        if candidates.is_empty() {
            return None;
        }
        self.ext_counter += 1;
        let (l, r) = (
            format!(" ext_l_{}", self.ext_counter),
            format!(" ext_r_{}", self.ext_counter),
        );
        let (lv, rv) = (Expr::Var(l.clone()), Expr::Var(r.clone()));
        let native = Expr::Binary {
            op,
            lhs: Box::new(lv.clone()),
            rhs: Box::new(rv.clone()),
        };
        let any = candidates.iter().any(|(rt, _)| rt == "Any");
        let chain = self.extension_chain(&candidates, (lhs, &lv), sym, &[rv], native.clone());
        // The value classes declare the operators themselves, whatever instance
        // an enclosing type class offers.
        let chain = match any {
            true => Expr::If {
                cond: Box::new(is_instance_of(&lv, "(Int|Long|Double|Float|Char|String)")),
                then: Box::new(native),
                els: Some(Box::new(chain)),
            },
            false => chain,
        };
        let stmt = |kind| Stmt { line: 0, kind };
        let bind = |name: String, init: &Expr| {
            stmt(StmtKind::Local {
                is_val: true,
                is_lazy: false,
                ty: None,
                name,
                init: Some(init.clone()),
            })
        };
        Some(Expr::Block(vec![
            bind(l, lhs),
            bind(r, rhs),
            stmt(StmtKind::Expr(chain)),
        ]))
    }

    /// The instance whose body is being compiled, when its type declares the
    /// extension `name`.
    fn enclosing_declarer(&self, name: &str) -> Option<Expr> {
        let mut exts = self.member_extensions.iter().filter(|e| e.name == name);
        exts.find_map(|ext| self.enclosing_instance(ext, None))
    }

    /// The qualified expression an imported bare name stands for, when the name
    /// bound to nothing else. `import scala.math.abs` makes `abs` mean
    /// `scala.math.abs`, and `abs(-3)` mean `scala.math.abs(-3)`.
    ///
    /// `args` are the call's, or empty for a bare read. The chain is built out
    /// of ordinary member accesses, so whatever already resolves the written
    /// form resolves this one — the import adds no new resolution rule, only a
    /// shorter spelling.
    ///
    /// Consulted only AFTER every binding has been tried, which is what gives
    /// Scala's rule that a definition shadows an import.
    fn imported(&self, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
        let path = self
            .imports
            .get(name)
            .cloned()
            .or_else(|| self.imported_wildcard(name))?;
        let path = &path;
        let (member, prefix) = path.split_last()?;
        let (first, rest) = prefix.split_first()?;
        let recv = rest
            .iter()
            .fold(Expr::Var(first.clone()), |recv, seg| Expr::Method {
                recv: Box::new(recv),
                name: seg.clone(),
                args: Vec::new(),
                line,
            });
        Some(Expr::Method {
            recv: Box::new(recv),
            name: member.clone(),
            args: args.to_vec(),
            line,
        })
    }

    /// The qualified path a bare name takes through a WILDCARD `import`, or
    /// `None` when no wildcard in scope provides that name.
    ///
    /// The gate is what makes this honest. A wildcard names no member, so a
    /// blind rewrite would turn every unresolved name into a member access on
    /// some imported package and report a worse error than `not found` when the
    /// guess was wrong. Instead each opened package is asked whether it
    /// actually provides the name, against the same tables the qualified
    /// spelling resolves through — so `import scala.math._` binds `sqrt` and
    /// leaves `nosuch` exactly as unresolved as it was.
    fn imported_wildcard(&self, name: &str) -> Option<Vec<String>> {
        self.wildcards.iter().find_map(|prefix| {
            let segs: Vec<&str> = prefix.iter().map(String::as_str).collect();
            let provides = match segs.as_slice() {
                ["math"] | ["scala", "math"] | ["Math"] | ["java", "lang", "Math"] => {
                    MATH_MEMBERS.contains(&name)
                }
                ["mutable"] | ["collection", "mutable"] | ["scala", "collection", "mutable"] => {
                    MUTABLE_MEMBERS.contains(&name)
                }
                ["io", "StdIn"] | ["scala", "io", "StdIn"] => STDIN_MEMBERS.contains(&name),
                // `import Color._` — a program's own object: its members, and
                // the types declared inside it, are bare names.
                // A class's companion is held under its internal name.
                [obj] => self
                    .objects
                    .get(self.companions.get(*obj).map_or(*obj, String::as_str))
                    .is_some_and(|m| m.vals.contains(name) || m.methods.contains(name)),
                _ => false,
            };
            if !provides {
                return None;
            }
            let mut full = prefix.clone();
            full.push(name.to_string());
            Some(full)
        })
    }

    /// Whether `recv` names the standard-library object `bare`: in full
    /// (`full`, e.g. `scala.Console`) or by its bare name when the program
    /// declares nothing of that name.
    fn is_library_object(&self, recv: &Expr, bare: &str, full: &[&str]) -> bool {
        match recv {
            Expr::Var(n) => n == bare && self.is_library_name(n) && !self.vals.contains_key(n),
            _ => is_package_path(recv, full),
        }
    }

    /// Whether `recv` names a library module (`Integer`, `Math`, `List`), whose
    /// members no class of the program implements: a capitalized name nothing
    /// in scope binds, or one of the numeric modules in full.
    fn is_library_module(&self, recv: &Expr) -> bool {
        let Expr::Var(n) = recv else {
            return boxed_module(recv).is_some() || math_module(recv).is_some();
        };
        let in_scope = self.vals.contains_key(n)
            || self.global_binds.contains(n)
            || self.companions.contains_key(n)
            || self.func_arity.contains_key(n)
            || self.imports.contains_key(n)
            || self.scope.as_ref().is_some_and(|s| s.slots.contains_key(n))
            || self
                .current_class
                .as_ref()
                .is_some_and(|(_, fields)| fields.contains(n));
        self.is_library_name(n) && !in_scope && (n == "math" || n.starts_with(char::is_uppercase))
    }

    /// Whether `recv` is `scala.io.StdIn`: in full, as `io.StdIn`, or as a
    /// bare `StdIn` an import brought into scope.
    fn is_stdin(&self, recv: &Expr) -> bool {
        let imported = self
            .imports
            .get("StdIn")
            .is_some_and(|p| p.join(".") == "scala.io.StdIn")
            || self.wildcards.iter().any(|w| w.join(".") == "scala.io");
        is_package_path(recv, &["io", "StdIn"])
            || (self.is_library_object(recv, "StdIn", &["scala", "io", "StdIn"])
                && (imported || !matches!(recv, Expr::Var(_))))
    }

    /// Whether `recv` owns an `exit(status)`: `sys` or `System`.
    fn is_exit_owner(&self, recv: &Expr) -> bool {
        self.is_library_object(recv, "sys", &["scala", "sys"])
            || self.is_library_object(recv, "System", &["java", "lang", "System"])
    }

    /// The qualified host name of a `java.lang.System` static, or of `sys.env`.
    fn system_member(&self, recv: &Expr, name: &str) -> Option<String> {
        if self.is_library_object(recv, "System", &["java", "lang", "System"])
            && !matches!(name, "exit" | "out" | "err" | "in")
        {
            return Some(format!("java.System.{name}"));
        }
        (name == "env" && self.is_library_object(recv, "sys", &["scala", "sys"]))
            .then(|| "java.System.sys$env".to_string())
    }

    /// `Console.println(x)`, `System.out.print(x)`, `Console.out.printf(fmt, …)`
    /// write to the same stream as Predef's `println`/`print`/`printf` (which
    /// are defined as `Console`'s), so they lower to the same node. `None` for
    /// any other call.
    fn console_print(&self, recv: &Expr, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
        let console = |e: &Expr| self.is_library_object(e, "Console", &["scala", "Console"]);
        let stream = console(recv)
            || matches!(recv, Expr::Method { recv: owner, name: out, args: a, .. }
                if out == "out"
                    && a.is_empty()
                    && (console(owner)
                        || self.is_library_object(owner, "System", &["java", "lang", "System"])));
        if !stream {
            return None;
        }
        match (name, args) {
            ("println", []) | ("println" | "print", [_]) => Some(Expr::Println {
                newline: name == "println",
                arg: args.first().cloned().map(Box::new),
            }),
            ("printf", [fmt, rest @ ..]) => Some(Expr::Println {
                newline: false,
                arg: Some(Box::new(Expr::Method {
                    recv: Box::new(fmt.clone()),
                    name: "format".to_string(),
                    args: rest.to_vec(),
                    line,
                })),
            }),
            _ => None,
        }
    }

    /// A `scala.io.StdIn` read (see [`crate::host::STDIN_READ`]).
    /// `readLine(text, args…)` first prints `text.format(args…)`, as `StdIn`'s
    /// prompting overload does.
    fn stdin_read(&mut self, name: &str, args: &[Expr], line: u32) -> Result<(), String> {
        if let [text, rest @ ..] = args {
            if name != "readLine" {
                return Err(format!(
                    "scalars: too many arguments for method {name} in object StdIn (line {line})"
                ));
            }
            let prompt = Expr::Method {
                recv: Box::new(text.clone()),
                name: "format".to_string(),
                args: rest.to_vec(),
                line,
            };
            self.println(false, Some(&prompt))?;
            self.b.emit(Op::Pop, line);
        }
        let k = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(k), line);
        self.b
            .emit(Op::CallBuiltin(crate::host::STDIN_READ, 1), line);
        Ok(())
    }

    /// The type of `this` in the body being compiled.
    fn enclosing_type(&self) -> Option<String> {
        match (&self.current_class, &self.current_object) {
            (Some((c, _)), _) => Some(self.self_type(c)),
            (None, object) => object.clone(),
        }
    }

    /// Whether an instance of `cname` responds to `method` — declared by the
    /// class/trait itself or inherited from its linearization.
    fn class_defines_method(&self, cname: &str, method: &str) -> bool {
        self.classes
            .get(cname)
            .is_some_and(|m| m.responds.contains(method))
    }

    /// The parameter count of the function a bare `name` denotes inside `cname`
    /// when it names a method taking one explicit clause (`xs.foreach(remove)`);
    /// `None` when the bare name is a call.
    fn method_value_arity(&self, cname: &str, name: &str) -> Option<usize> {
        let (params, sig, captured) = self
            .owners(cname)?
            .into_iter()
            .find_map(|o| self.func_sig.get(&method_sub_name(o, name)))?;
        let explicit = sig.iter().filter(|s| !s.implicit_clause);
        let one_clause = sig
            .iter()
            .all(|s| s.implicit_clause || !(s.clause_start || s.by_name || s.vararg));
        let n = explicit.count().min(params.len() - captured);
        (n > 0 && one_clause).then_some(n)
    }

    /// The type that owns `cname`'s implementation of `method` (the subroutine
    /// `Owner$method` a call on a `cname` instance lands in).
    fn method_owner(&self, cname: &str, method: &str) -> Option<String> {
        self.method_index.get(method).and_then(|v| {
            v.iter()
                .find(|(tag, _)| tag == cname)
                .map(|(_, owner)| owner.clone())
        })
    }

    /// The type owning a singleton's implementation of `method`. Falls back to
    /// the object itself so a plain `object`'s `def` keeps its `Name$m` name.
    fn object_method_owner(&self, obj: &str, method: &str) -> String {
        self.method_owner(obj, method)
            .unwrap_or_else(|| obj.to_string())
    }

    /// Lower `super.m(args)` inside a class/trait method: resolve `m` in the
    /// enclosing type's linearization *after* the type itself and call that
    /// implementation directly with the current `this`.
    /// `qual` is the `T` of a static `super[T].m`: the search starts at `T` and
    /// runs down `T`'s own linearization, and the call is static even in a
    /// trait.
    fn super_call(
        &mut self,
        name: &str,
        args: &[Expr],
        line: u32,
        qual: Option<&str>,
    ) -> Result<(), String> {
        let qualified = match qual {
            None => None,
            Some(q) => {
                let (owner, parents) = match (&self.current_class, &self.current_object) {
                    (Some((c, _)), _) => (c.clone(), self.classes.get(c).map(|m| &m.parents)),
                    (None, Some(o)) => (o.clone(), self.objects.get(o).map(|m| &m.parents)),
                    (None, None) => (String::new(), None),
                };
                if !parents.is_some_and(|ps| ps.iter().any(|p| p == q)) {
                    return Err(format!(
                        "scalars: {q} does not name a parent of {owner} (line {line})"
                    ));
                }
                let mut lin = vec![q.to_string()];
                lin.extend(
                    self.classes
                        .get(q)
                        .map(|m| m.supers.clone())
                        .unwrap_or_default(),
                );
                Some(lin)
            }
        };
        let Some((cname, _)) = self.current_class.clone() else {
            // `super.m` in a singleton `object`'s method: the first supertype in
            // its linearization that implements `m`, called with the singleton
            // as `this` (an object method has no receiver slot of its own).
            if let Some(obj) = self.current_object.clone() {
                let supers = qualified.clone().unwrap_or_else(|| {
                    self.objects
                        .get(&obj)
                        .map(|m| m.supers.clone())
                        .unwrap_or_default()
                });
                let owner = supers
                    .iter()
                    .find(|s| self.type_declares_method(s, name))
                    .cloned()
                    .ok_or_else(|| {
                        format!("scalars: no supertype of {obj} defines `{name}` (line {line})")
                    })?;
                self.materialize_object(&obj)?;
                for a in args {
                    self.expr(a)?;
                }
                let sub = self.sub_name(&owner, name, args.len())?;
                let nidx = self.b.add_name(&sub);
                self.b.emit(Op::Call(nidx, args.len() as u8 + 1), line);
                return Ok(());
            }
            return Err(format!("scalars: `super` outside a class (line {line})"));
        };
        // Inside a TRAIT, `super` is the next implementation in the
        // linearization of whatever class the trait is mixed into, which only
        // the runtime receiver knows.
        if qualified.is_none() && self.classes.get(&cname).is_some_and(|m| m.is_trait) {
            let this = self.resolve_place("this");
            self.emit_load(this);
            for a in args {
                self.expr(a)?;
            }
            for s in [cname.as_str(), name] {
                let c = self.b.add_constant(Value::str(s.to_string()));
                self.b.emit(Op::LoadConst(c), line);
            }
            self.b.emit(
                Op::CallBuiltin(crate::host::SUPER_DYN, args.len() as u8 + 3),
                line,
            );
            return Ok(());
        }
        let supers = match (qualified, self.classes.get(&cname)) {
            (Some(lin), _) => lin,
            (None, Some(m)) => m.supers.clone(),
            (None, None) => Vec::new(),
        };
        // The first supertype that owns an implementation of `m`.
        let owner = supers
            .iter()
            .find(|s| self.type_declares_method(s, name))
            .cloned()
            .ok_or_else(|| {
                format!("scalars: no supertype of {cname} defines `{name}` (line {line})")
            })?;
        let this = self.resolve_place("this");
        self.emit_load(this);
        for a in args {
            self.expr(a)?;
        }
        let sub = self.sub_name(&owner, name, args.len())?;
        let nidx = self.b.add_name(&sub);
        self.b.emit(Op::Call(nidx, args.len() as u8 + 1), line);
        Ok(())
    }

    /// Whether type `ty` itself implements `method`. `super` resolves against
    /// the declarations, not the dispatch table: the table is keyed by concrete
    /// tag, and a trait whose method every subtype re-inherits never appears in
    /// it as an owner.
    fn type_declares_method(&self, ty: &str, method: &str) -> bool {
        self.classes
            .get(ty)
            .is_some_and(|m| m.own_methods.contains(method))
    }

    /// Emit a read of `this.field` (the receiver is the `this` slot).
    fn emit_field_get_this(&mut self, field: &str) {
        let this = self.resolve_place("this");
        self.emit_load(this);
        let c = self.b.add_constant(Value::str(field.to_string()));
        self.b.emit(Op::LoadConst(c), 0);
        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), 0);
        // A BY-NAME constructor parameter's field holds the caller's thunk, so
        // the read is a call. Forcing at the READ, once per read, is what makes
        // `class H(v: => Int) { def get = v }` answer a new value each time.
        if self.field_is_by_name(field) {
            self.b.emit(Op::CallBuiltin(crate::host::APPLY, 0), 0);
        }
    }

    /// Whether `field` is a by-name constructor parameter of the class being
    /// compiled. A by-name parameter is private to its class (Scala rejects
    /// `val` on one), so the question only ever has to be asked of the enclosing
    /// class, never of an arbitrary receiver's.
    fn field_is_by_name(&self, field: &str) -> bool {
        self.current_class
            .as_ref()
            .and_then(|(cname, _)| self.classes.get(cname))
            .is_some_and(|m| m.by_name_params.iter().any(|p| p == field))
    }

    /// Finish a compound assignment whose *current value* is already on the
    /// stack, leaving the new value there.
    ///
    /// Scala resolves `x += e` by preferring the `+=` **method** when the
    /// receiver has one and falling back to `x = x + e` otherwise, which is a
    /// static choice this frontend cannot make: a `ListBuffer` mutates in place
    /// and answers itself, an `Int` adds. So the choice is made at run time —
    /// [`crate::host::IS_GROWABLE`] asks the receiver, and only the taken branch
    /// runs. A program with no mutable collection in it still emits exactly the
    /// arithmetic it did before, because the test is only emitted for `+=`/`-=`.
    /// `target` is the width of the binding being updated; the result's width is
    /// that combined with the operand's, exactly as for the `x = x op e` form
    /// Scala expands this to.
    fn compound_tail(
        &mut self,
        op: AssignOp,
        value: &Expr,
        target: NumTy,
        place: Option<&Expr>,
    ) -> Result<(), String> {
        let w = target.combine(self.num_ty(value));
        // `f += x` on a `Float` is ONE 32-bit operation, not a 64-bit one
        // narrowed afterwards — the same reason the binary path routes through
        // the host. A `Float` target is also proof the receiver is not a
        // growable collection, so the `+=` member test below is skipped with it.
        if w == NumTy::Float32 {
            if let Some(bop) = compound_binop(op) {
                self.expr(value)?;
                self.emit_f32_arith(bop, 0);
                self.assign_result_is_unit();
                return Ok(());
            }
        }
        if !matches!(op, AssignOp::Add | AssignOp::Sub) {
            if self.compound_user_op(op, value, w)? {
                self.assign_result_is_unit();
                return Ok(());
            }
            self.expr(value)?;
            match op {
                AssignOp::Div => self.b.emit(Op::CallBuiltin(crate::host::SDIV, 2), 0),
                _ => self.b.emit(compound_op(op), 0),
            };
            self.narrow(w, 0);
            self.assign_result_is_unit();
            return Ok(());
        }
        // No mutable collection in the program: `+=` can only be arithmetic,
        // so emit exactly the two ops it emitted before this feature existed.
        if !self.has_mutable {
            self.compound_arith(op, value, w, place)?;
            self.assign_result_is_unit();
            return Ok(());
        }
        let method = if op == AssignOp::Add { "+=" } else { "-=" };
        self.b.emit(Op::Dup, 0);
        self.b.emit(Op::CallBuiltin(crate::host::IS_GROWABLE, 1), 0);
        let to_arith = self.b.emit(Op::JumpIfFalse(0), 0);
        // Growable: `recv.+=(value)` mutates and answers the receiver.
        let stored = place.and_then(|p| self.stored(p, method, std::slice::from_ref(value)));
        self.expr(stored.as_ref().map_or(value, |s| &s[0]))?;
        let nc = self.b.add_constant(Value::str(method.to_string()));
        self.b.emit(Op::LoadConst(nc), 0);
        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 3), 0);
        self.assign_result_is_stack_top();
        let to_end = self.b.emit(Op::Jump(0), 0);
        let arith = self.b.current_pos();
        self.b.patch_jump(to_arith, arith);
        // Only this branch is arithmetic — the growable one answers a collection,
        // which must not be narrowed.
        self.compound_arith(op, value, w, place)?;
        self.assign_result_is_unit();
        let end = self.b.current_pos();
        self.b.patch_jump(to_end, end);
        Ok(())
    }

    /// The `x = x op e` half of a compound assignment: push `e`, apply the
    /// operator to the current value beneath it, narrow the result.
    ///
    /// `s += p` is that same expansion, so it concatenates — and Scala renders
    /// `p` through its `toString`, which for a user override the `Op::Add`
    /// numeric hook cannot run. It takes the same [`crate::host::SADD`] reroute
    /// the binary `+` takes, under the same [`Compiler::needs_render`] gate, so
    /// an ordinary `n += 1` keeps the two ops it always had.
    ///
    /// `place` is the target being updated, `None` where it is not a plain
    /// binding. A target that may be a collection takes the binary path's
    /// reroute too ([`Compiler::may_be_collection`]): `ts += x` on an immutable
    /// sorted set is `ts = ts + x`, its member.
    fn compound_arith(
        &mut self,
        op: AssignOp,
        value: &Expr,
        w: NumTy,
        place: Option<&Expr>,
    ) -> Result<(), String> {
        if self.compound_user_op(op, value, w)? {
            return Ok(());
        }
        self.expr(value)?;
        let collection = w == NumTy::Unknown
            && self.has_explicit_ordering
            && place.map_or(true, |p| self.may_be_collection(p));
        if op == AssignOp::Sub && collection {
            self.b.emit(Op::CallBuiltin(crate::host::SSUB_VM, 2), 0);
        } else if op == AssignOp::Add && (collection || self.needs_render(value)) {
            self.b.emit(Op::CallBuiltin(crate::host::SADD, 2), 0);
        } else {
            self.b.emit(compound_op(op), 0);
        }
        self.narrow(w, 0);
        Ok(())
    }

    /// `p += q` where `p` may hold an instance of a class declaring `+`: SLS
    /// 6.12.4 expands it to `p = p + q`, so the arithmetic half goes through
    /// [`Self::user_operator`] like the infix form. The current value is on the
    /// stack; it is parked in a temporary that the binary lowering reads back.
    /// Answers `false` (emitting nothing) for a statically numeric target or a
    /// program whose classes declare no such operator.
    fn compound_user_op(&mut self, op: AssignOp, value: &Expr, w: NumTy) -> Result<bool, String> {
        let Some(bop) = compound_binop(op) else {
            return Ok(false);
        };
        if w != NumTy::Unknown || !self.method_index.contains_key(user_operator_name(bop)) {
            return Ok(false);
        }
        self.obj_counter += 1;
        let tn = format!(" cop_l{}", self.obj_counter);
        let t = self.declare_place(&tn);
        self.emit_store(t);
        self.binary(bop, &Expr::Var(tn), value)?;
        Ok(true)
    }

    /// Record that the value of the compound assignment being lowered is the
    /// one already on the stack — the `op=` member half, whose result is the
    /// receiver it mutated. Copies it out; the stack is left as it was, so the
    /// caller's own use of the value (a write-back, a `Pop`) is unaffected.
    ///
    /// A no-op in statement position, where nothing reads the value: the ops
    /// below are emitted only for [`Expr::CompoundAssign`].
    fn assign_result_is_stack_top(&mut self) {
        if let Some(p) = self.assign_result {
            self.b.emit(Op::Dup, 0);
            self.emit_store(p);
        }
    }

    /// Record that the value of the compound assignment being lowered is `()` —
    /// the `x = x op e` half, which is an assignment, and an assignment's value
    /// in Scala is `Unit`. The arithmetic result stays on the stack for the
    /// write-back; only the recorded answer differs.
    fn assign_result_is_unit(&mut self) {
        if let Some(p) = self.assign_result {
            self.emit_unit(0);
            self.emit_store(p);
        }
    }

    /// Lower a compound assignment that is read for its VALUE rather than run
    /// for its effect — `println(buf += 1)`, `val r = (n -= 2)`.
    ///
    /// The effect is lowered by exactly the statement path the effect-only forms
    /// take, so the two cannot drift: the target is evaluated once, the growable
    /// test is the same one, the write-back is the same write-back. The only
    /// addition is the slot each half of that path stores its answer into, which
    /// is loaded here once both halves have rejoined.
    fn compound_assign_expr(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
        line: u32,
    ) -> Result<(), String> {
        self.obj_counter += 1;
        // The leading space keeps the name out of the user namespace.
        let slot = self.declare_place(&format!(" ca{}", self.obj_counter));
        let saved = self.assign_result.replace(slot);
        let lowered = match target {
            Expr::Var(name) => self.name_assign(name, op, value, line),
            place => self.place_assign(place, op, value, line),
        };
        self.assign_result = saved;
        lowered?;
        self.emit_load(slot);
        Ok(())
    }

    /// `target op= value` where the target's class (or the singleton it names)
    /// declares `op=` itself: that member is called, and nothing is assigned
    /// (SLS 6.12.4). A `val` of a class not known here can mean nothing else.
    fn member_assign(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
        line: u32,
    ) -> Result<bool, String> {
        if op == AssignOp::Assign || self.method_index.is_empty() && self.objects.is_empty() {
            return Ok(false);
        }
        let method = assign_op_method(op);
        let class = match (target, &self.current_class) {
            (Expr::Var(this), Some((class, _))) if this == "this" => Some(class.clone()),
            _ => self.class_of(target),
        };
        let declares = match class {
            Some(class) => self.class_defines_method(&class, method),
            None => matches!(target, Expr::Var(n)
                if self.objects.get(n).is_some_and(|o| o.methods.contains(method))
                    || self.vals.get(n) == Some(&true) && self.method_index.contains_key(method)),
        };
        if !declares {
            return Ok(false);
        }
        self.method(target, method, std::slice::from_ref(value), line)?;
        self.assign_result_is_stack_top();
        self.b.emit(Op::Pop, 0);
        Ok(true)
    }

    /// Lower an assignment whose target is a plain name — `x = e`, `x += e`.
    ///
    /// Four targets hide behind one name, and which one it is depends on where
    /// the name was bound: a `val` (growable only), a `var` field of the class
    /// being compiled, a `val`/`var` of the object being compiled, or an
    /// ordinary local/global binding.
    fn name_assign(
        &mut self,
        name: &str,
        op: AssignOp,
        value: &Expr,
        line: u32,
    ) -> Result<(), String> {
        if self.member_assign(&Expr::Var(name.to_string()), op, value, line)? {
            return Ok(());
        }
        // Scala rejects reassignment to a `val` at compile time; so do
        // we — except for `+=`/`-=`, which on a `val` can only be the
        // growable-collection method (`val buf = ListBuffer(); buf += x`
        // is the idiom). It lowers as that call, so a `val Int` still
        // fails, with the "value += is not a member of Int" message.
        if self.vals.get(name) == Some(&true) {
            if matches!(op, AssignOp::Add | AssignOp::Sub) {
                let m = if op == AssignOp::Add { "+=" } else { "-=" };
                let recv = Expr::Var(name.to_string());
                let stored = self.stored(&recv, m, std::slice::from_ref(value));
                let args = stored.as_deref().unwrap_or(std::slice::from_ref(value));
                self.emit_smethod(&recv, m, args, line)?;
                // Statically the member half, with no arithmetic branch to
                // merge with: the call's own result is the value.
                self.assign_result_is_stack_top();
                self.b.emit(Op::Pop, 0);
                return Ok(());
            }
            return Err(format!(
                "scalars: reassignment to val `{name}` (line {line})"
            ));
        }
        let is_local = self
            .scope
            .as_ref()
            .is_some_and(|s| s.slots.contains_key(name));
        // A `var` field assignment inside a method mutates the heap record.
        if !is_local {
            if let Some((_, fields)) = &self.current_class {
                if fields.contains(name) {
                    return self.field_assign(name, op, value, line);
                }
            }
            // `v = e` where the enclosing class or object declares the setter
            // `v_=`: the call `this.v_=(e)`.
            let setter = format!("{name}_=");
            let owner = match (&self.current_class, &self.current_object) {
                (Some((c, _)), _)
                    if self
                        .classes
                        .get(c)
                        .is_some_and(|m| m.responds.contains(&setter)) =>
                {
                    Some(Expr::Var("this".to_string()))
                }
                (_, Some(o)) if self.method_index.contains_key(&setter) => {
                    Some(Expr::Var(o.clone()))
                }
                _ => None,
            };
            if let Some(recv) = owner {
                return self.select_assign(&recv, name, op, value, line);
            }
            // A `var` reassignment inside an object method updates its
            // `Name.val` global.
            if let Some(obj) = self.current_object.clone() {
                if self
                    .objects
                    .get(&obj)
                    .is_some_and(|m| m.vals.contains(name))
                {
                    return self.object_val_assign(&obj, name, op, value);
                }
            }
        }
        let place = self.resolve_place(name);
        let boxed = self.is_boxed(name);
        // `x = e`, or `x <op>= e` → the current value then the operator.
        if op == AssignOp::Assign {
            self.expr(value)?;
            // The declared width of the TARGET, applied to whatever was
            // assigned — the same conversion the declaration made.
            if let Some(c) = self.widths.get(name).and_then(|w| w.conv.clone()) {
                self.emit_conv(&c, line);
            }
        } else {
            self.emit_load(place);
            if boxed {
                self.b.emit(Op::CallBuiltin(crate::host::CELL_GET, 1), 0);
            }
            let target = self.widths.get(name).map_or(NumTy::Unknown, |w| w.num);
            self.compound_tail(op, value, target, Some(&Expr::Var(name.to_string())))?;
        }
        self.unwind_check_dropping(1);
        // A boxed `var` is written through its cell, so the write is
        // seen by every closure that captured it.
        if boxed {
            self.emit_load(place);
            self.b.emit(Op::CallBuiltin(crate::host::CELL_SET, 2), 0);
            self.b.emit(Op::Pop, 0);
        } else {
            self.emit_store(place);
        }
        Ok(())
    }

    /// Lower a compound assignment whose target is not a plain name —
    /// `a(i) += 1`, `m(k) *= 2`, `obj.field += 1`.
    ///
    /// Scala resolves `l op= r` (SLS 6.12.4) by preferring an `op=` **member**
    /// on `l` and falling back to `l = l op r`. For an *application* target that
    /// expansion is `l.update(args, l.apply(args) op r)`, which is what the
    /// index arm emits; the preference for a `+=` member is the same run-time
    /// test every other compound assignment takes ([`Compiler::compound_tail`]),
    /// so an element that is itself growable (`m(k) += 7` over `ListBuffer`
    /// values) mutates in place and the write-back stores the handle the slot
    /// already held.
    ///
    /// The receiver and every index are evaluated ONCE, into temporaries,
    /// because Scala evaluates them once and they may have side effects
    /// (`counts(next()) += 1` must not advance twice).
    fn place_assign(
        &mut self,
        place: &Expr,
        op: AssignOp,
        value: &Expr,
        stmt_line: u32,
    ) -> Result<(), String> {
        if self.member_assign(place, op, value, stmt_line)? {
            return Ok(());
        }
        let (recv, args, line) = match place {
            // `a(i)` reaches here as a bare call from `primary`, or as an
            // `apply` on a computed receiver (`xs.head(i)`) — the same two
            // shapes the plain `a(i) = v` sugar accepts.
            Expr::Call { name, args, line } => (Expr::Var(name.clone()), args.clone(), *line),
            Expr::Method {
                recv,
                name,
                args,
                line,
            } if name == "apply" => ((**recv).clone(), args.clone(), *line),
            // `obj.field op= e` — a selection with no argument list.
            Expr::Method {
                recv,
                name,
                args,
                line,
            } if args.is_empty() => {
                return self.select_assign(recv, name, op, value, *line);
            }
            // A target that cannot be assigned to at all — `(buf += 1) += 2`,
            // `f() += 1`. SLS 6.12.4 offers two readings and only one of them
            // applies here: there is nothing to store back into, so the `l = l
            // op r` expansion does not exist and the `op=` MEMBER is the whole
            // meaning. Scala rejects a receiver without that member at compile
            // time; here the method lookup rejects it at run time.
            other => return self.member_compound(other, op, value, stmt_line),
        };
        self.obj_counter += 1;
        let n = self.obj_counter;
        // The leading space keeps these names out of the user namespace.
        self.expr(&recv)?;
        let r = self.declare_place(&format!(" pa_r{n}"));
        self.emit_store(r);
        let mut idx = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            self.expr(a)?;
            let s = self.declare_place(&format!(" pa_a{n}_{i}"));
            self.emit_store(s);
            idx.push(s);
        }
        // A class of the program may be the receiver: both halves are then its
        // own members, dispatched as any call to them is.
        if self.method_index.contains_key("update") {
            let held = Expr::Var(format!(" pa_r{n}"));
            let mut at: Vec<Expr> = (0..idx.len())
                .map(|i| Expr::Var(format!(" pa_a{n}_{i}")))
                .collect();
            self.method(&held, "apply", &at, line)?;
            self.compound_tail(op, value, NumTy::Unknown, None)?;
            let updated = format!(" pa_v{n}");
            let place = self.declare_place(&updated);
            self.emit_store(place);
            at.push(Expr::Var(updated));
            self.method(&held, "update", &at, line)?;
            self.b.emit(Op::Pop, 0);
            return Ok(());
        }
        // `recv.update(idx…, recv.apply(idx…) op value)` — the update call's
        // receiver and indices are pushed first, then the new element value.
        self.emit_load(r);
        for s in &idx {
            self.emit_load(*s);
        }
        self.emit_load(r);
        for s in &idx {
            self.emit_load(*s);
        }
        let ac = self.b.add_constant(Value::str("apply".to_string()));
        self.b.emit(Op::LoadConst(ac), line);
        self.b.emit(
            Op::CallBuiltin(crate::host::SMETHOD, idx.len() as u8 + 2),
            line,
        );
        self.compound_tail(op, value, self.num_ty(place), None)?;
        let uc = self.b.add_constant(Value::str("update".to_string()));
        self.b.emit(Op::LoadConst(uc), line);
        self.b.emit(
            Op::CallBuiltin(crate::host::SMETHOD, idx.len() as u8 + 3),
            line,
        );
        self.b.emit(Op::Pop, 0); // discard the `Unit` result
        Ok(())
    }

    /// Lower `l op= e` where `l` is not a target that can be assigned to —
    /// `(buf += 1) += 2`, `f() += 1`.
    ///
    /// Only the `op=` MEMBER half of SLS 6.12.4 exists for these, so there is no
    /// growable test to make and no write-back to emit: the call IS the whole
    /// lowering, and its result is the value.
    fn member_compound(
        &mut self,
        target: &Expr,
        op: AssignOp,
        value: &Expr,
        line: u32,
    ) -> Result<(), String> {
        self.emit_smethod(
            target,
            assign_op_method(op),
            std::slice::from_ref(value),
            line,
        )?;
        self.assign_result_is_stack_top();
        self.b.emit(Op::Pop, 0);
        Ok(())
    }

    /// Lower `obj.field = e` and `obj.field op= e` — an assignment through an
    /// explicit receiver, the counterpart of [`Compiler::field_assign`]'s
    /// implicit `this`.
    ///
    /// Scala's "prefer the `op=` member" rule decides more here than it does for
    /// a name: when the current value is growable the member call mutates it in
    /// place and there is nothing to store back, and the receiver need not be a
    /// record at all (`buffers.head += 3` selects a method, not a field). So the
    /// growable test picks not just the operation but whether a write-back is
    /// emitted; only the arithmetic branch performs one.
    ///
    /// A plain `=` has no current value to read and no operator to apply, so it
    /// skips all of that and stores straight into the field.
    fn select_assign(
        &mut self,
        recv: &Expr,
        field: &str,
        op: AssignOp,
        value: &Expr,
        line: u32,
    ) -> Result<(), String> {
        // A singleton's `var` is a GLOBAL, not a heap-record field — the read
        // path lowers `Cfg.n` to `GetVar("Cfg.n")` — so writing it through the
        // record builtins would look for a member that was never there. Route
        // it to the same global the object's own methods write.
        if let Expr::Var(name) = recv {
            // `Animal.count = 1` where `Animal` is a class: its companion.
            let obj = self
                .companions
                .get(name)
                .filter(|_| !self.objects.contains_key(name))
                .unwrap_or(name)
                .clone();
            if self
                .objects
                .get(&obj)
                .is_some_and(|m| m.vals.contains(field))
            {
                return self.object_val_assign(&obj, field, op, value);
            }
        }
        // The field's declared-type conversion, when the receiver's class is
        // known statically — `c.w = 4` on a `var w: Double` stores `4.0`.
        let conv = self
            .class_of(recv)
            .and_then(|c| self.classes.get(&c))
            .and_then(|m| m.field_convs.get(field).cloned());
        if op == AssignOp::Assign {
            if let Some(setter) = self.user_setter(field) {
                // `obj.f = v` is `obj.f_=(v)` when a class declares that setter.
                self.method(recv, &setter, std::slice::from_ref(value), line)?;
                self.b.emit(Op::Pop, 0);
                return Ok(());
            }
            self.expr(recv)?;
            let fc = self.b.add_constant(Value::str(field.to_string()));
            self.b.emit(Op::LoadConst(fc), line);
            self.expr(value)?;
            if let Some(c) = &conv {
                self.emit_conv(c, line);
            }
            self.b.emit(Op::CallBuiltin(crate::host::OBJ_SET, 3), line);
            self.assign_result_is_unit();
            self.b.emit(Op::Pop, 0); // discard the `Unit` result
            return Ok(());
        }
        self.obj_counter += 1;
        let n = self.obj_counter;
        self.expr(recv)?;
        let r_name = format!(" ps_r{n}");
        let r = self.declare_place(&r_name);
        self.emit_store(r);
        // The current value, read once through the ordinary selection path.
        if self.method_index.contains_key(field) {
            // A user-defined getter is resolved statically, by class tag.
            self.method(&Expr::Var(r_name.clone()), field, &[], line)?;
        } else {
            self.emit_load(r);
            let fc = self.b.add_constant(Value::str(field.to_string()));
            self.b.emit(Op::LoadConst(fc), line);
            self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), line);
        }
        if matches!(op, AssignOp::Add | AssignOp::Sub) && self.has_mutable {
            let method = if op == AssignOp::Add { "+=" } else { "-=" };
            self.b.emit(Op::Dup, 0);
            self.b.emit(Op::CallBuiltin(crate::host::IS_GROWABLE, 1), 0);
            let to_arith = self.b.emit(Op::JumpIfFalse(0), 0);
            // Growable: the member call mutates in place, so no write-back.
            let held = Expr::Method {
                recv: Box::new(recv.clone()),
                name: field.to_string(),
                args: Vec::new(),
                line,
            };
            let stored = self.stored(&held, method, std::slice::from_ref(value));
            self.expr(stored.as_ref().map_or(value, |s| &s[0]))?;
            let mc = self.b.add_constant(Value::str(method.to_string()));
            self.b.emit(Op::LoadConst(mc), line);
            self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 3), line);
            self.assign_result_is_stack_top();
            self.b.emit(Op::Pop, 0);
            let to_end = self.b.emit(Op::Jump(0), 0);
            let arith = self.b.current_pos();
            self.b.patch_jump(to_arith, arith);
            self.emit_place_store((r, &r_name), field, op, value, conv.as_ref(), line)?;
            let end = self.b.current_pos();
            self.b.patch_jump(to_end, end);
            return Ok(());
        }
        self.emit_place_store((r, &r_name), field, op, value, conv.as_ref(), line)
    }

    /// `xs ++= ys` / `xs --= ys` on a `var`. A growable collection has the
    /// member and mutates in place, answering itself; anything else has no
    /// `++=` member, so SLS 6.12.4 expands it to `xs = xs ++ ys`, whose value
    /// is `()`. Which one applies is a property of the value the `var` holds,
    /// so the choice is made at run time by the same [`crate::host::IS_GROWABLE`]
    /// test `+=` takes.
    fn var_bulk_assign(
        &mut self,
        var: &str,
        op_assign: &str,
        arg: &Expr,
        line: u32,
    ) -> Result<(), String> {
        let target = Expr::Var(var.to_string());
        self.expr(&target)?;
        self.b.emit(Op::Dup, 0);
        self.b.emit(Op::CallBuiltin(crate::host::IS_GROWABLE, 1), 0);
        let to_expand = self.b.emit(Op::JumpIfFalse(0), 0);
        self.expr(arg)?;
        let mc = self.b.add_constant(Value::str(op_assign.to_string()));
        self.b.emit(Op::LoadConst(mc), line);
        self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 3), line);
        let to_end = self.b.emit(Op::Jump(0), 0);
        let expand = self.b.current_pos();
        self.b.patch_jump(to_expand, expand);
        self.b.emit(Op::Pop, 0);
        let updated = Expr::Method {
            recv: Box::new(target),
            name: op_assign.trim_end_matches('=').to_string(),
            args: vec![arg.clone()],
            line,
        };
        self.name_assign(var, AssignOp::Assign, &updated, line)?;
        self.emit_unit(line);
        let end = self.b.current_pos();
        self.b.patch_jump(to_end, end);
        Ok(())
    }

    /// The setter method `field_=` when some class declares one: an assignment
    /// `obj.field = v` is then the call `obj.field_=(v)`, as in Scala.
    fn user_setter(&self, field: &str) -> Option<String> {
        let setter = format!("{field}_=");
        self.method_index.contains_key(&setter).then_some(setter)
    }

    /// The arithmetic half of [`Compiler::select_assign`]: the field's current
    /// value is on the stack, so finish the operation and store it back with
    /// [`OBJ_SET`].
    fn emit_place_store(
        &mut self,
        target: (Place, &str),
        field: &str,
        op: AssignOp,
        value: &Expr,
        conv: Option<&Conv>,
        line: u32,
    ) -> Result<(), String> {
        let (r, r_name) = target;
        self.compound_tail(op, value, NumTy::Unknown, None)?;
        if let Some(c) = conv {
            self.emit_conv(c, line);
        }
        // OBJ_SET pops `[recv, name, value]`, so the computed value is parked in
        // a temporary while the receiver and name are pushed under it.
        self.obj_counter += 1;
        let t = self.declare_place(&format!(" ps_v{}", self.obj_counter));
        self.emit_store(t);
        if let Some(setter) = self.user_setter(field) {
            let recv = Expr::Var(r_name.to_string());
            let new = Expr::Var(format!(" ps_v{}", self.obj_counter));
            self.method(&recv, &setter, &[new], line)?;
            self.b.emit(Op::Pop, 0);
            return Ok(());
        }
        self.emit_load(r);
        let fc = self.b.add_constant(Value::str(field.to_string()));
        self.b.emit(Op::LoadConst(fc), line);
        self.emit_load(t);
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_SET, 3), line);
        self.b.emit(Op::Pop, 0); // discard the `Unit` result
        Ok(())
    }

    /// Lower a `var` field assignment inside a method (`field <op>= e`) to an
    /// in-place [`OBJ_SET`] on `this` (a compound op reads the field first).
    fn field_assign(
        &mut self,
        field: &str,
        op: AssignOp,
        value: &Expr,
        line: u32,
    ) -> Result<(), String> {
        // OBJ_SET pops `[this, name, value]`.
        let this = self.resolve_place("this");
        self.emit_load(this);
        let c = self.b.add_constant(Value::str(field.to_string()));
        self.b.emit(Op::LoadConst(c), line);
        if op == AssignOp::Assign {
            self.expr(value)?;
        } else {
            self.emit_field_get_this(field);
            self.compound_tail(op, value, NumTy::Unknown, None)?;
        }
        // The field's declared type converts what is stored, as its declaration
        // did: `var z: Double = 0` then `z = n` holds `n.toDouble`.
        let conv = self
            .current_class
            .as_ref()
            .and_then(|(c, _)| self.classes.get(c))
            .and_then(|m| m.field_convs.get(field).cloned());
        if let Some(c) = conv {
            self.emit_conv(&c, line);
        }
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_SET, 3), line);
        self.b.emit(Op::Pop, 0); // discard the `Unit` result
        Ok(())
    }

    /// Lower a `var` reassignment inside an object method to a store into the
    /// object's `Name.val` global.
    fn object_val_assign(
        &mut self,
        obj: &str,
        name: &str,
        op: AssignOp,
        value: &Expr,
    ) -> Result<(), String> {
        self.emit_object_guard(obj);
        let g = self.b.add_name(&object_field_global(obj, name));
        if op == AssignOp::Assign {
            self.expr(value)?;
        } else {
            self.b.emit(Op::GetVar(g), 0);
            self.compound_tail(op, value, NumTy::Unknown, None)?;
        }
        self.unwind_check_dropping(1);
        self.b.emit(Op::SetVar(g), 0);
        Ok(())
    }

    /// After a binding's initializer is on the stack: when the binding is an
    /// implicit `Ordering[C]`, register it as `C`'s default ordering, so the
    /// collection methods that take an implicit ordering (`sorted`, `max`, `min`,
    /// `sortBy`'s key aside) use it. The value stays on the stack.
    fn emit_ordering_registration(&mut self, name: &str, ty: Option<&str>, line: u32) {
        let Some(elem) = ty.and_then(crate::parser::ordering_elem) else {
            return;
        };
        // An object member's entry is qualified (`Obj.ord`); its binding is
        // still compiled under the bare member name.
        let is_implicit =
            |n: &String| n == name || n.rsplit_once('.').is_some_and(|(_, member)| member == name);
        if !self.implicits.iter().any(|(n, _)| is_implicit(n)) {
            return;
        }
        self.b.emit(Op::Dup, line);
        let k = self.b.add_constant(Value::str(elem));
        self.b.emit(Op::LoadConst(k), line);
        self.b.emit(Op::CallBuiltin(crate::host::ORD_REG, 2), line);
        self.b.emit(Op::Pop, line);
    }

    /// Whether `name` is free for the library: no class or object of the
    /// program declares it.
    fn is_library_name(&self, name: &str) -> bool {
        !self.classes.contains_key(name) && !self.objects.contains_key(name)
    }

    /// The bulk method a varargs call on a library collection with a trailing
    /// `xs: _*` argument lowers to, and its arguments with the spread unwrapped.
    fn library_spread(&self, name: &str, args: &[Expr]) -> Option<(&'static str, Vec<Expr>)> {
        let user_declared = self.classes.values().any(|c| c.responds.contains(name))
            || self.objects.values().any(|o| o.methods.contains(name));
        if user_declared {
            return None;
        }
        Self::bulk_spread(name, args)
    }

    /// [`Self::library_spread`] whatever the program declares.
    fn bulk_spread(name: &str, args: &[Expr]) -> Option<(&'static str, Vec<Expr>)> {
        let bulk = match name {
            "append" => "appendAll",
            "prepend" => "prependAll",
            "enqueue" => "++=",
            "format" => crate::host::FORMAT_SPREAD,
            // `StringContext`'s interpolators.
            "s" => "s$spread",
            "raw" => "raw$spread",
            _ => return None,
        };
        let (last, init) = args.split_last()?;
        let operand = spread_operand(std::slice::from_ref(last))?;
        // `String.format(fmt, xs: _*)` reaches here with the format among the
        // leading arguments; its own lowering re-enters with `fmt` as receiver.
        if bulk == crate::host::FORMAT_SPREAD && !init.is_empty() {
            return None;
        }
        let mut out = init.to_vec();
        out.push(operand);
        Some((bulk, out))
    }

    /// Lower `new Class(args)` / a `case class` companion `apply` — both invoke
    /// the class's `Class$new` constructor subroutine, which builds the record.
    fn construct(&mut self, name: &str, args: &[Expr], line: u32) -> Result<(), String> {
        // `new RuntimeException("…")` and friends: built-in throwables have no
        // user `class` declaration, so they construct through the host rather
        // than a `Class$new` subroutine. A user class of the same name wins —
        // shadowing a JDK name is legal Scala.
        if !self.classes.contains_key(name) {
            if let Some(fqn) = crate::host::throwable_fqn(name) {
                return self.construct_throwable(name, fqn, args, line);
            }
            // `new Regex("…")` is the constructor spelling of `"…".r`; both make
            // the same `Regex` value, so it lowers to the same `r` method. The
            // second parameter list (group names) is not modeled.
            // `new Object` / `new AnyRef` — a bare instance with no fields,
            // equal only to itself.
            if matches!(name, "Object" | "AnyRef" | "java.lang.Object") && args.is_empty() {
                for c in ["java.lang.Object", ""] {
                    let k = self.b.add_constant(Value::str(c.to_string()));
                    self.b.emit(Op::LoadConst(k), line);
                }
                self.b.emit(Op::LoadFalse, line);
                self.b.emit(Op::LoadFalse, line);
                self.b.emit(Op::CallBuiltin(crate::host::OBJ_NEW, 4), line);
                return Ok(());
            }
            // `new Random()` / `new Random(seed)` — `scala.util.Random` and
            // `java.util.Random` share one generator.
            if matches!(
                name,
                "Random" | "java.util.Random" | "scala.util.Random" | "util.Random"
            ) && args.len() <= 1
            {
                for a in args {
                    self.expr(a)?;
                }
                self.b.emit(
                    Op::CallBuiltin(crate::host::RANDOM_NEW, args.len() as u8),
                    line,
                );
                return Ok(());
            }
            // `new String(chars)` / `new String(s)` / `new String()` — the
            // copy constructors, which answer the same text `String.valueOf`
            // does for an `Array[Char]` or a `String`.
            // `new MathContext(precision[, mode])` — `HALF_UP` unless given.
            if matches!(name, "MathContext" | "java.math.MathContext")
                && matches!(args.len(), 1 | 2)
                && self.is_library_name("MathContext")
            {
                self.expr(&args[0])?;
                match args.get(1) {
                    Some(m) => self.expr(m)?,
                    None => {
                        let k = self.b.add_constant(Value::str("HALF_UP".to_string()));
                        self.b.emit(Op::LoadConst(k), line);
                    }
                }
                self.b.emit(Op::CallBuiltin(crate::host::MATH_CTX, 2), line);
                return Ok(());
            }
            if matches!(name, "String" | "java.lang.String") {
                let build = Expr::Method {
                    recv: Box::new(Expr::Var("String".to_string())),
                    name: crate::host::STRING_INIT.to_string(),
                    args: args.to_vec(),
                    line,
                };
                return self.expr(&build);
            }
            if name == "Regex" && args.len() == 1 {
                self.expr(&args[0])?;
                let m = self.b.add_constant(Value::str("r".to_string()));
                self.b.emit(Op::LoadConst(m), line);
                self.b.emit(Op::CallBuiltin(crate::host::SMETHOD, 2), line);
                return Ok(());
            }
        }
        let arity = match self.classes.get(name) {
            Some(meta) if meta.is_trait => {
                return Err(format!(
                    "scalars: trait {name} is abstract; it cannot be instantiated (line {line})"
                ))
            }
            Some(meta) => meta.arity,
            None => return Err(format!("scalars: not found: type {name} (line {line})")),
        };
        // What the class captures travels after the arguments the program wrote.
        let (args, captures) = match args {
            [written @ .., Expr::Collection { ctor, elems, .. }]
                if ctor == crate::scoping::CAPTURES =>
            {
                (written, elems.as_slice())
            }
            _ => (args, &[][..]),
        };
        // An auxiliary constructor (`def this(…)`) taking this many arguments.
        let aux = crate::parser::aux_ctor_name(name, args.len());
        if args.len() != arity && self.func_arity.contains_key(&aux) {
            return self.expr(&Expr::Call {
                name: aux,
                args: args.iter().chain(captures).cloned().collect(),
                line,
            });
        }
        let filled = self.ctor_implicit_args(name, args, line)?;
        let args = self.adapt_ctor_args(name, filled.as_deref().unwrap_or(args), line)?;
        if args.len() != arity {
            return Err(format!(
                "scalars: {name} takes {arity} constructor argument(s), found {} (line {line})",
                args.len()
            ));
        }
        for a in args.iter().chain(captures) {
            self.expr(a)?;
        }
        let nidx = self.b.add_name(&ctor_name(name));
        self.b
            .emit(Op::Call(nidx, (args.len() + captures.len()) as u8), line);
        Ok(())
    }

    /// A construction's arguments with the constructor's implicit clause added,
    /// when only that clause is missing.
    fn ctor_implicit_args(
        &self,
        class: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<Option<Vec<Expr>>, String> {
        let Some(clause) = self.ctor_implicits.get(class) else {
            return Ok(None);
        };
        if args.len() != clause.first {
            return Ok(None);
        }
        let mut subst = Vec::new();
        for (ty, arg) in clause.param_tys.iter().zip(args) {
            if let (Some(ty), Some(actual)) = (ty, self.static_type_name(arg)) {
                let (ty, actual) = (normalize_type(ty), normalize_type(&actual));
                unify_type(&ty, &actual, &clause.tparams, &mut subst);
            }
        }
        let mut out = args.to_vec();
        for ty in clause.param_tys[clause.first..].iter().flatten() {
            let ty = substitute_type(ty, &subst);
            let found = self.resolve_implicit(&ty, line).or_else(|e| {
                let other = library_instance(&ty).or_else(|| self.sole_instance(&ty));
                other.ok_or(e)
            })?;
            out.push(found);
        }
        Ok(Some(out))
    }

    /// The same for a CONSTRUCTOR: place named arguments and splice the default
    /// of every omitted parameter.
    ///
    /// A `case class P(x: Int, y: String = "d")` is constructed `P(1)`, and a
    /// primary constructor takes named arguments as readily as `copy` does. The
    /// defaults are held unevaluated and spliced here rather than evaluated
    /// once at declaration, because that is where Scala evaluates them — a
    /// default with a side effect runs per construction that omits it, and not
    /// at all otherwise.
    fn adapt_ctor_args(&self, name: &str, args: &[Expr], line: u32) -> Result<Vec<Expr>, String> {
        let Some(meta) = self.classes.get(name) else {
            return Ok(args.to_vec());
        };
        let named_any = args.iter().any(|a| matches!(a, Expr::NamedArg { .. }));
        // `new C(1, 2, 3)` / `C(xs: _*)` — the trailing arguments are one
        // repeated parameter: an `ArraySeq`, or the spread sequence itself.
        if meta.vararg && !named_any && meta.arity > 0 && args.len() >= meta.arity - 1 {
            let fixed = meta.arity - 1;
            let rest = &args[fixed..];
            let packed = match spread_operand(rest) {
                Some(e) => e,
                None => {
                    let declared = self.class_param_tys.get(name).and_then(|t| t.last());
                    let own = self.class_tparams.get(name).map_or(&[][..], Vec::as_slice);
                    let ty = declared.and_then(Option::as_deref);
                    repeated(rest.to_vec(), ty, own)
                }
            };
            let mut out = args[..fixed].to_vec();
            out.push(packed);
            return Ok(out);
        }
        if !named_any && args.len() >= meta.arity && meta.by_name_params.is_empty() {
            return Ok(args.to_vec());
        }
        let params = &meta.field_names[..meta.arity.min(meta.field_names.len())];
        let mut slots: Vec<Option<Expr>> = vec![None; params.len()];
        let mut pos = 0usize;
        for a in args {
            match a {
                Expr::NamedArg { name: pn, value } => {
                    let Some(i) = params.iter().position(|p| p == pn) else {
                        return Err(format!(
                            "scalars: {name} has no parameter named `{pn}` (line {line})"
                        ));
                    };
                    if slots[i].is_some() {
                        return Err(format!(
                            "scalars: parameter `{pn}` of {name} is given twice (line {line})"
                        ));
                    }
                    slots[i] = Some((**value).clone());
                }
                _ => {
                    if pos >= params.len() {
                        return Err(format!(
                            "scalars: too many arguments for {name} (line {line})"
                        ));
                    }
                    slots[pos] = Some(a.clone());
                    pos += 1;
                }
            }
        }
        let mut out = Vec::with_capacity(params.len());
        for (i, slot) in slots.into_iter().enumerate() {
            match slot.or_else(|| meta.param_defaults.get(i).cloned().flatten()) {
                // A by-name parameter is passed as the zero-argument thunk the
                // constructor stores and each read forces — the same lowering
                // `adapt_args` gives a `def`'s by-name parameter.
                Some(e) if meta.by_name_params.contains(&params[i]) => out.push(Expr::Lambda {
                    params: Vec::new(),
                    body: Box::new(e),
                    partial: false,
                }),
                Some(e) => out.push(e),
                // Left for the arity check to report, which names the class and
                // the counts.
                None => return Ok(args.to_vec()),
            }
        }
        Ok(out)
    }

    /// Rewrite a written argument list into the exact positional list the
    /// callee's frame expects.
    ///
    /// Four Scala parameter-list features all resolve here, because all four are
    /// decided at the CALL site by the callee's signature:
    ///
    /// * a named argument (`f(b = 3, a = 4)`) moves to its parameter's position;
    /// * an omitted parameter with a default gets the default expression
    ///   spliced in — Scala evaluates it at the call site and only when the
    ///   argument is missing, which is exactly what splicing the unevaluated
    ///   expression here reproduces (Scala 3 forbids a default that reads
    ///   another parameter of the same list, so there is nothing else it could
    ///   depend on);
    /// * the trailing arguments of a repeated parameter (`xs: Int*`) collapse
    ///   into one `ArraySeq`, the class Scala hands a varargs method;
    /// * a by-name argument (`x: => Int`) is wrapped in a zero-argument thunk,
    ///   which [`Compiler::var_ref`] forces at each use inside the body.
    ///
    /// Trailing parameters synthesized by [`crate::resolve`]'s nested-`def`
    /// lifting are passed through untouched: the caller already appended those
    /// arguments, and they sit AFTER the written ones.
    /// The lambda an UNDER-applied call to `name` denotes, or `None` when the
    /// call supplies every parameter it has to.
    ///
    /// Scala eta-expands a call that leaves parameters unsupplied, which is how
    /// a curried `def add(a: Int)(b: Int)` is partially applied: the clauses are
    /// flattened into one parameter list here, so `add(10)` arrives as a
    /// one-argument call on a two-parameter `def` and must answer `b =>
    /// add(10, b)`. Without this it called `add` with one argument and the
    /// second parameter held `null`.
    ///
    /// Every shape the argument adaptation already handles is left to it: a
    /// missing parameter that has a DEFAULT is filled at the call site, a
    /// VARARG absorbs zero arguments, and a NAMED argument may supply a later
    /// parameter than its position suggests. None of those is an under-applied
    /// call, so all three answer `None`.
    fn eta_partial(&self, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
        let (params, sig, captured) = self.func_sig.get(name)?;
        let visible = params.len().checked_sub(*captured)?;
        let (args, captures) = args.split_at(args.len().saturating_sub(*captured));
        if args.len() >= visible || args.iter().any(|a| matches!(a, Expr::NamedArg { .. })) {
            return None;
        }
        if sig[args.len()..visible]
            .iter()
            .any(|p| p.default.is_some() || p.vararg)
        {
            return None;
        }
        // Only a call that stops AT a clause boundary eta-expands. One that
        // stops inside a clause is a missing argument, which Scala rejects and
        // `adapt_args` reports; answering a function for it would accept a
        // program the reference does not.
        if !sig.get(args.len())?.clause_start {
            return None;
        }
        // An `implicit` / `using` clause is not written at the call site — it is
        // SUPPLIED (see `Compiler::implicit_args`), so a call that stops in
        // front of one is complete rather than partially applied. Without this
        // `def f(x: Int)(implicit m: Int)` called `f(1)` answered a function.
        if sig[args.len()].implicit_clause || aligned_args(&sig[..visible], args).is_some() {
            return None;
        }
        // Exactly the NEXT clause, not every remaining parameter: `def add3(a:
        // Int)(b: Int)(c: Int)` applied to one argument is `Int => Int => Int`,
        // so `add3(1)` is a ONE-parameter function whose body is itself an
        // under-applied call. That inner call eta-expands here in turn, one
        // clause per step, which is what makes `add3(1)(2)(3)` work through the
        // chain of `apply`s the parser builds for it. Taking all the remaining
        // parameters at once gave a two-parameter lambda that `(2)` then called
        // with one argument, leaving the third `null`.
        let next = (args.len() + 1..visible)
            .find(|&i| sig[i].clause_start)
            .unwrap_or(visible);
        let missing: Vec<String> = (args.len()..next).map(|i| format!("$eta{i}")).collect();
        let mut full = args.to_vec();
        full.extend(missing.iter().map(|p| Expr::Var(p.clone())));
        full.extend_from_slice(captures);
        Some(Expr::Lambda {
            params: missing,
            body: Box::new(Expr::Call {
                name: name.to_string(),
                args: full,
                line,
            }),
            partial: false,
        })
    }

    /// The arguments an `implicit` / `using` clause contributes to a call on
    /// `name` that did not write them, resolved from the implicit scope by
    /// declared TYPE — which is the only thing that selects one.
    ///
    /// `None` when the callee has no implicit clause, when the call already
    /// supplied it, or when the scope holds nothing of the right type; the
    /// last case leaves the call exactly as it was, so an unresolved implicit
    /// is reported by the ordinary arity path rather than by a guess.
    /// The binding that satisfies an implicit of declared type `ty`, or an
    /// error naming why not.
    ///
    /// Resolution here is a match on the declared type's TEXT, which is what
    /// this frontend can do without a type system: `Int` finds `given Int`, and
    /// `Sh[Int]` finds `given Sh[Int]`. Two candidates of one type is an ERROR
    /// rather than a silent pick, because that is what Scala reports and the
    /// alternative is a program whose behaviour depends on declaration order.
    fn resolve_implicit(&self, ty: &str, line: u32) -> Result<Expr, String> {
        let ty = normalize_type(ty);
        if let Some(label) = self.boundary_label(&ty) {
            return Ok(label);
        }
        // The innermost scope's candidates shadow the outer ones. A given of a
        // block this body is not written in is a last resort: a body reached
        // through a type declared there does not know its surroundings.
        let (foreign, own): (Vec<_>, Vec<_>) = self
            .implicits
            .outermost()
            .iter()
            .partition(|(n, _)| self.block_givens.contains(n));
        let scopes = self.implicits.scopes().map(|s| s.iter().collect());
        let hits = scopes
            .chain([own, foreign])
            .map(|scope: Vec<&(String, String)>| self.candidates(&ty, &scope))
            .find(|hits| !hits.is_empty())
            .unwrap_or_default();
        if hits.is_empty() {
            if let Some(e) = self.conditional_instance(&ty, line, 0) {
                return Ok(e);
            }
        }
        match hits.as_slice() {
            [one] => Ok(implicit_ref(&one.0, line)),
            [] => Err(format!(
                "scalars: no given instance of type {ty} was found (line {line})"
            )),
            many => Err(format!(
                "scalars: ambiguous given instances: {} both match type {ty} (line {line})",
                many.iter()
                    .map(|(n, _)| n.as_str())
                    .collect::<Vec<_>>()
                    .join(" and ")
            )),
        }
    }

    /// The givens of one scope that provide `ty`: those declared with it, else
    /// those of a subtype.
    fn candidates<'a>(
        &self,
        ty: &str,
        scope: &[&'a (String, String)],
    ) -> Vec<&'a (String, String)> {
        let pick = |fits: &dyn Fn(&str) -> bool| -> Vec<&'a (String, String)> {
            scope.iter().copied().filter(|(_, t)| fits(t)).collect()
        };
        let exact = pick(&|t| normalize_type(t) == ty);
        if exact.is_empty() {
            return pick(&|t| self.as_supertype(t, ty).as_deref() == Some(ty));
        }
        exact
    }

    /// The `scala.util.boundary` label a `using Label[T]` takes: the innermost
    /// given one whose `T` is not known to differ.
    fn boundary_label(&self, wanted: &str) -> Option<Expr> {
        if !is_boundary_label(wanted) || self.classes.contains_key("Label") {
            return None;
        }
        let differs = |t: &str| match (type_arg_of(t), type_arg_of(wanted)) {
            (Some(a), Some(b)) => a != b && is_value_type(&a) && is_value_type(&b),
            _ => false,
        };
        self.implicits
            .iter()
            .rev()
            .find(|(_, t)| is_boundary_label(t) && !differs(t))
            .map(|(n, _)| implicit_ref(n, 0))
    }

    /// The label a `break` leaves through: the innermost given one its `value`
    /// fits.
    fn break_label(&mut self, value: Option<&Expr>, line: u32) -> Result<(), String> {
        let value = value.and_then(|v| self.static_type_name(v));
        let wanted = value.map_or("Label".to_string(), |t| format!("Label[{t}]"));
        let label = self.boundary_label(&wanted).ok_or_else(|| {
            format!("scalars: `break` outside any `boundary` (no given Label) on line {line}")
        })?;
        self.expr(&label)
    }

    /// What the context function parameter `name` is applied to where it is
    /// read: the givens of its parameter types. `None` for a plain by-name one.
    fn context_givens(&self, name: &str) -> Result<Option<Vec<Expr>>, String> {
        let ty = self.widths.get(name).and_then(|w| w.ty.as_deref());
        ty.and_then(crate::parser::context_function)
            .map(|(types, _)| types.iter().map(|t| self.resolve_implicit(t, 0)).collect())
            .transpose()
    }

    /// The instance type `t` seen as the class that `wanted` names, when `t`'s
    /// class extends it: a `Monoid[Int]` is a `Semigroup[Int]`, the type
    /// argument passed on.
    fn as_supertype(&self, t: &str, wanted: &str) -> Option<String> {
        let t = normalize_type(t);
        let (class, args) = t.split_once('[')?;
        let base = wanted.split('[').next()?;
        let supers = &self.classes.get(class)?.supers;
        supers
            .iter()
            .any(|s| s == base)
            .then(|| format!("{base}[{args}"))
    }

    /// The one instance of `ty`'s type class in the program, for a `ty` whose
    /// argument is a type parameter this frontend could not bind (a class's own
    /// `A`): with a single candidate, the one the reference accepted.
    fn sole_instance(&self, ty: &str) -> Option<Expr> {
        let ty = normalize_type(ty);
        let (class, arg) = ty.split_once('[')?;
        let arg = arg.strip_suffix(']')?;
        if arg.len() > 2 || !arg.starts_with(char::is_uppercase) || self.classes.contains_key(arg) {
            return None;
        }
        let mut hits = self
            .implicits
            .iter()
            .filter(|(_, t)| normalize_type(t).split('[').next() == Some(class));
        match (hits.next(), hits.next()) {
            (Some((name, _)), None) => Some(implicit_ref(name, 0)),
            _ => None,
        }
    }

    /// An instance of `ty` built from a CONDITIONAL given (see
    /// [`Program::cond_givens`]): the first whose result type unifies with
    /// `ty`, constructed with each of its `using` instances resolved in turn
    /// (`Show[List[Int]]` from `given [A](using Show[A]): Show[List[A]]` is
    /// `new listShow(intShow)`). `depth` bounds the recursion.
    fn conditional_instance(&self, ty: &str, line: u32, depth: usize) -> Option<Expr> {
        if depth > 8 {
            return None;
        }
        for cg in &self.cond_givens {
            let mut subst: Vec<(String, String)> = Vec::new();
            let result = self
                .as_supertype(&cg.result, ty)
                .unwrap_or_else(|| normalize_type(&cg.result));
            if !unify_type(&result, ty, &cg.tparams, &mut subst) {
                continue;
            }
            let mut args = Vec::with_capacity(cg.needs.len());
            for need in &cg.needs {
                let want = normalize_type(&substitute_type(need, &subst));
                let arg = self
                    .resolve_implicit(&want, line)
                    .ok()
                    .or_else(|| self.conditional_instance(&want, line, depth + 1))?;
                args.push(arg);
            }
            return Some(given_instance(cg, args, line));
        }
        None
    }

    /// What the callee's type parameters are bound to at this call site, as
    /// `(type param, concrete type)`.
    ///
    /// The rule is bounded and deliberately simple, and it has exactly two
    /// halves. A type parameter is inferred from a VALUE parameter declared to
    /// be exactly that parameter — `def show[A](x: A)(using Sh[A])` called
    /// `show(1)` binds `A` to the static type of `1` — or from one declared
    /// `C[A]`, whose argument's ELEMENT type is read by
    /// [`Compiler::element_type_name`], so `def chain[A](xs: List[A])(using
    /// Sh[A])` resolves at `chain(List(1, 2, 3))`.
    ///
    /// Nothing else: not a two-argument constructor (`Map[K, V]` says nothing
    /// about which of them a value stands for), not a nested one, not a return
    /// position. Those need a real type system, and guessing there would resolve
    /// to the wrong given rather than report that it could not.
    fn infer_type_args(&self, name: &str, args: &[Expr]) -> Vec<(String, String)> {
        let Some(f) = self.func_type_params.get(name) else {
            return Vec::new();
        };
        let Some((params, sig, _)) = self.func_sig.get(name) else {
            return Vec::new();
        };
        let mut out: Vec<(String, String)> = Vec::new();
        // An argument whose static type is nameable binds every type parameter
        // its declared type mentions, at any depth (`xs: List[A]` against a
        // `List[Int]`, `p: (A, B)` against an `(Int, String)`).
        for (i, p) in sig.iter().enumerate().take(params.len().min(args.len())) {
            let (Some(pty), Some(st)) = (p.ty.as_deref(), self.static_type_name(&args[i])) else {
                continue;
            };
            let mut local = out.clone();
            if unify_type(&normalize_type(pty), &normalize_type(&st), f, &mut local) {
                out = local;
            }
        }
        for tp in f {
            if out.iter().any(|(t, _)| t == tp) {
                continue;
            }
            for (i, p) in sig.iter().enumerate().take(params.len().min(args.len())) {
                let Some(pty) = p.ty.as_deref().map(str::trim) else {
                    continue;
                };
                let found = if pty == tp.as_str() {
                    self.static_type_name(&args[i])
                } else if type_arg_of(pty).as_deref() == Some(tp.as_str()) {
                    self.element_type_name(&args[i])
                } else {
                    None
                };
                if let Some(t) = found {
                    out.push((tp.clone(), t));
                    break;
                }
            }
        }
        out
    }

    /// The static type of the ELEMENTS of a collection expression, for the one
    /// shape it can be read from without a type system: a literal built by a
    /// collection factory, whose first element is right there.
    ///
    /// This is what makes `def chain[A](xs: List[A])(using sh: Sh[A])` resolvable
    /// at `chain(List(1, 2, 3))`. Without it `A` stayed unbound, the `using`
    /// clause went unfilled, and the call was left to an arity path that pads
    /// with `null` rather than reporting — so the program did not fail on the
    /// unresolved given, it failed on `value head is not a member of Null`,
    /// where the reference runs it.
    fn element_type_name(&self, e: &Expr) -> Option<String> {
        let Expr::Collection { ctor, elems, .. } = e else {
            return None;
        };
        if !SEQ_CTORS.contains(&ctor.as_str()) {
            return None;
        }
        self.static_type_name(elems.first()?)
    }

    /// The name of an expression's static type, for the shapes this frontend
    /// can name one for. `None` where it cannot — which stops inference rather
    /// than guessing.
    fn static_type_name(&self, e: &Expr) -> Option<String> {
        self.on_chain(e, |l| &mut l.ty, || self.static_type_of(e))
    }

    fn static_type_of(&self, e: &Expr) -> Option<String> {
        if let Expr::Call { name, args, .. } = e {
            if name == crate::parser::TYPED {
                return match args.as_slice() {
                    [Expr::Lambda { .. }, _] => None,
                    [_, Expr::Str(ty)] => Some(ty.clone()),
                    _ => None,
                };
            }
        }
        if let Expr::Var(n) = e {
            if let Some(w) = self.analysed_param(n) {
                return w.shape.or_else(|| w.num.name().map(str::to_string));
            }
            if let Some(t) = self.widths.get(n).and_then(|w| w.ty.clone()) {
                return Some(t);
            }
        }
        if let Some(t) = self.typed_call_result(e) {
            return Some(t);
        }
        if let Some(t) = self.constructed_type(e) {
            return Some(t);
        }
        if let Some(t) = self.declared_result(e) {
            return Some(t);
        }
        if let Some(cls) = self.class_of(e) {
            return Some(cls);
        }
        if let Some(t) = self.method_result_type(e) {
            return Some(t);
        }
        if let Some(t) = self.value_member_type(e) {
            return Some(t);
        }
        // A tuple literal of nameable components is `(A, B)`, and `Option(x)` an
        // `Option[A]`: the shapes a `using` clause is resolved against.
        if let Expr::Tuple(xs) = e {
            if xs.len() >= 2 {
                let parts: Option<Vec<String>> =
                    xs.iter().map(|x| self.static_type_name(x)).collect();
                return parts.map(|p| format!("({})", p.join(", ")));
            }
        }
        if let Expr::Call { name, args, .. } = e {
            if name == "StringContext" && self.is_library_name(name) {
                return Some(name.clone());
            }
            if matches!(name.as_str(), "BigInt" | "BigDecimal") && self.is_library_name(name) {
                return Some(name.clone());
            }
            if name == "Option" && args.len() == 1 && self.is_library_name(name) {
                return Some(format!("Option[{}]", self.static_type_name(&args[0])?));
            }
        }
        // `Map("a" -> 1)` is a `Map[String, Int]`.
        if let Expr::Collection { ctor, elems, targs } = e {
            if ctor == "Map" && targs.is_empty() && !elems.is_empty() {
                let mut entries = elems.iter().map(|x| match x {
                    Expr::Tuple(kv) if kv.len() == 2 => self.static_type_name(x),
                    _ => None,
                });
                let first = entries.next()??;
                let same = entries.all(|t| t.as_ref() == Some(&first));
                let kv = first.trim_matches(['(', ')']);
                return same.then(|| format!("Map[{kv}]"));
            }
        }
        // A sequence literal of nameable elements: `List(1, 2)` is a `List[Int]`,
        // which is what lets a `using Show[A]` resolve at `p(List(1, 2))`.
        if let Expr::Collection { ctor, elems, targs } = e {
            // Written type arguments ARE the type (`Array[AnyRef]("a")`).
            if !targs.is_empty() {
                return Some(format!(
                    "{}[{}]",
                    simple_type_name_of(ctor),
                    targs.join(", ")
                ));
            }
            if SEQ_CTORS.contains(&ctor.as_str()) && !elems.is_empty() {
                let first = self.static_type_name(&elems[0])?;
                let same = elems[1..]
                    .iter()
                    .all(|x| self.static_type_name(x).as_deref() == Some(first.as_str()));
                return same.then(|| format!("{}[{first}]", simple_type_name_of(ctor)));
            }
        }
        // A call to a user `def` — including the hoisted body of an
        // `extension` — is typed by its declared return type. This is what lets
        // one extension chain into another (`5.sq.dbl`).
        let called: Option<String> = match e {
            Expr::Call { name, .. } => self.func_ret_ty.get(name).cloned(),
            Expr::Method { recv, name, .. } => self
                .extension_for(recv, name)
                .and_then(|f| self.func_ret_ty.get(&f).cloned()),
            _ => None,
        };
        if let Some(t) = called {
            return Some(base_type(&t));
        }
        Some(
            match e {
                Expr::Str(_) => "String",
                Expr::Bool(_) => "Boolean",
                Expr::Char(_) => "Char",
                Expr::Float(_) => "Double",
                Expr::Float32(_) => "Float",
                Expr::Long(_) => "Long",
                _ => self.num_ty_of(e).name()?,
            }
            .to_string(),
        )
    }

    /// The applied type of a generic class's construction, its type arguments
    /// inferred from the constructor's: `Id(5)` is an `Id[Int]`.
    fn constructed_type(&self, e: &Expr) -> Option<String> {
        let (Expr::New { name, args, .. } | Expr::Call { name, args, .. }) = e else {
            return None;
        };
        let constructs =
            matches!(e, Expr::New { .. }) || self.classes.get(name).is_some_and(|m| m.is_case);
        let tparams = self.class_tparams.get(name).filter(|t| !t.is_empty())?;
        if !constructs {
            return None;
        }
        let mut subst = Vec::new();
        for (ty, arg) in self.class_param_tys.get(name)?.iter().zip(args) {
            if let (Some(ty), Some(actual)) = (ty, self.static_type_name(arg)) {
                unify_type(
                    &normalize_type(ty),
                    &normalize_type(&actual),
                    tparams,
                    &mut subst,
                );
            }
        }
        let bound = |p: &String| subst.iter().find(|(v, _)| v == p).map(|(_, t)| t.as_str());
        let targs: Option<Vec<&str>> = tparams.iter().map(bound).collect();
        Some(format!("{name}[{}]", targs?.join(",")))
    }

    /// The declared result type of a call on a member of the program — a bare
    /// call on a sibling, or a selection from a receiver whose class is known —
    /// seen from the receiver's type arguments.
    fn declared_result(&self, e: &Expr) -> Option<String> {
        let (key, recv_ty) = match e {
            Expr::Call { name, .. } if !self.func_sig.contains_key(name) => {
                (self.sibling_key(name)?, None)
            }
            Expr::Method { recv, name, .. } => {
                let key = self.member_call_key(recv, name, false)?;
                let ty = match recv.as_ref() {
                    Expr::Var(o) if self.objects.contains_key(o) => None,
                    _ => self.static_type_name(recv),
                };
                (key, ty)
            }
            _ => return None,
        };
        // An override may leave its type to be inferred from what it overrides.
        let (named, method) = key.rsplit_once('$')?;
        let supers = match self.classes.get(named) {
            Some(c) => &c.supers,
            None => &self.objects.get(named)?.supers,
        };
        let (owner, ret) = std::iter::once(named)
            .chain(supers.iter().map(String::as_str))
            .find_map(|o| Some((o, self.func_ret_ty.get(&method_sub_name(o, method))?)))?;
        // A method's own type parameter stands for a type its arguments decide.
        let own = self.func_type_params.get(&key)?;
        let words = type_words(ret);
        if words.iter().any(|w| own.contains(w)) {
            return None;
        }
        let Some(tparams) = self.class_tparams.get(owner).filter(|t| !t.is_empty()) else {
            return Some(normalize_type(ret));
        };
        if !words.iter().any(|w| tparams.contains(w)) {
            return Some(normalize_type(ret));
        }
        match recv_ty {
            None => (owner == named).then(|| normalize_type(ret)),
            Some(ty) => {
                let args = self.instance_type_args(&ty, owner)?;
                let subst: Vec<_> = tparams.iter().cloned().zip(args).collect();
                (subst.len() == tparams.len())
                    .then(|| substitute_type(&normalize_type(ret), &subst))
            }
        }
    }

    /// The error scalac reports for a `java.util.Arrays` member whose array
    /// argument has no matching overload. The JDK declares each over the
    /// primitive arrays and `Object[]`; a Scala `Array[String]` (or of any
    /// reference type but `AnyRef`/`Any`) is invariant and matches none of them,
    /// and `sort`/`binarySearch` have no `boolean[]` form. `None` when the
    /// call is fine — or when the element type cannot be named, which is left
    /// to run rather than guessed.
    fn arrays_overload_error(&self, name: &str, args: &[Expr], line: u32) -> Option<String> {
        if !matches!(
            name,
            "sort" | "toString" | "binarySearch" | "fill" | "equals"
        ) {
            return None;
        }
        // `sort(T[], Comparator)` and `sort(T[], int, int, Comparator)` are
        // generic, so any reference array matches them.
        if name == "sort" && matches!(args.len(), 2 | 4) {
            return None;
        }
        let ty = normalize_type(&self.static_type_name(args.first()?)?);
        let elem = ty.strip_prefix("Array[")?.strip_suffix(']')?;
        let fine = match elem {
            "Int" | "Long" | "Double" | "Float" | "Char" | "Short" | "Byte" | "AnyRef" | "Any"
            | "Object" | "java.lang.Object" => true,
            "Boolean" => !matches!(name, "sort" | "binarySearch"),
            _ => false,
        };
        (!fine).then(|| {
            format!(
                "scalars: None of the overloaded alternatives of method {name} in object Arrays match arguments ({ty}) (line {line})"
            )
        })
    }

    /// The static type of a member of a value type (`String`, the numeric
    /// types, `Char`, `Boolean`) whose result type is fixed — `toString`,
    /// `length`, `toDouble`, … — and of a `+` with a `String` on either side.
    fn value_member_type(&self, e: &Expr) -> Option<String> {
        const VALUE_TYPES: &[&str] = &[
            "String", "Int", "Long", "Double", "Float", "Char", "Boolean",
        ];
        if let Expr::Binary { op, lhs, rhs } = e {
            let (l, r) = (self.static_type_name(lhs), self.static_type_name(rhs));
            let either = |t: &str| l.as_deref() == Some(t) || r.as_deref() == Some(t);
            if *op == BinOp::Add && either("String") {
                return Some("String".to_string());
            }
            // Numeric promotion: the wider operand's type.
            let numeric = |t: &Option<String>| {
                matches!(t.as_deref(), Some("Int" | "Long" | "Float" | "Double"))
            };
            if matches!(
                op,
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
            ) && numeric(&l)
                && numeric(&r)
            {
                let t = ["Double", "Float", "Long"]
                    .into_iter()
                    .find(|t| either(t))
                    .unwrap_or("Int");
                return Some(t.to_string());
            }
            return None;
        }
        let Expr::Method {
            recv, name, args, ..
        } = e
        else {
            return None;
        };
        let rt = self.static_type_name(recv)?;
        if !VALUE_TYPES.contains(&rt.as_str()) || !args.is_empty() {
            return None;
        }
        Some(
            match (rt.as_str(), name.as_str()) {
                (_, "toString") => "String",
                (_, "toInt") => "Int",
                (_, "toLong") => "Long",
                (_, "toDouble") => "Double",
                ("String", "length" | "size") => "Int",
                ("String", "trim" | "toUpperCase" | "toLowerCase" | "reverse") => "String",
                _ => return None,
            }
            .to_string(),
        )
    }

    /// The static type of a library method call whose result type follows
    /// from its receiver's: the element (`head`, `last`, `apply`, `max`,
    /// `get`), an `Option` of it (`headOption`, `lastOption`, `find`), or the
    /// receiver's own type (`filter`, `take`, `sorted`, …).
    fn method_result_type(&self, e: &Expr) -> Option<String> {
        if let Some(t) = sorted_view_type(e) {
            return Some(t.to_string());
        }
        let Expr::Method {
            recv, name, args, ..
        } = e
        else {
            return None;
        };
        let rt = normalize_type(&self.static_type_name(recv)?);
        if args.is_empty() {
            if let Some(t) = self.component_type(&rt, name) {
                return Some(t);
            }
        }
        let (head, targs) = rt.split_once('[')?;
        let parts = split_type_args(targs.strip_suffix(']')?);
        let [elem] = parts.as_slice() else {
            return None;
        };
        let seq = SEQ_CTORS.contains(&head) || matches!(head, "Seq" | "IndexedSeq");
        let option = head == "Option";
        Some(match (name.as_str(), args.len()) {
            ("head" | "last" | "max" | "min", 0) if seq => elem.to_string(),
            ("apply", 1) if seq => elem.to_string(),
            ("headOption" | "lastOption" | "maxOption" | "minOption", 0) if seq => {
                format!("Option[{elem}]")
            }
            ("find", 1) if seq => format!("Option[{elem}]"),
            (
                "filter" | "filterNot" | "take" | "drop" | "takeRight" | "dropRight" | "takeWhile"
                | "dropWhile" | "sortBy" | "sortWith",
                1,
            ) if seq => rt.clone(),
            ("tail" | "init" | "reverse" | "sorted" | "distinct", 0) if seq => rt.clone(),
            // `xs.map(f)` is a collection of `f`'s result type, read off its body
            // with the parameter standing as a value of the element type.
            ("map", 1) if seq || option => {
                let Expr::Lambda {
                    params,
                    body,
                    partial: false,
                } = &args[0]
                else {
                    return None;
                };
                let [p] = params.as_slice() else {
                    return None;
                };
                let witness = type_witness(elem)?;
                let t = self.static_type_name(&subst_param(body, p, &witness))?;
                format!("{head}[{t}]")
            }
            ("get", 0) if option => elem.to_string(),
            ("getOrElse", 1) if option => elem.to_string(),
            _ => return None,
        })
    }

    /// The declared type of the component `name` of a value of type `ty`: a
    /// tuple's `_1`, or a field the constructor of a class of the program
    /// declares, seen from `ty`'s type arguments.
    fn component_type(&self, ty: &str, name: &str) -> Option<String> {
        if let Some(parts) = ty.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
            let parts = split_type_args(parts);
            let at: usize = name.strip_prefix('_')?.parse().ok()?;
            let part = parts.get(at.checked_sub(1)?);
            return part.filter(|_| parts.len() > 1).map(|t| t.to_string());
        }
        let class = base_type(ty);
        let meta = self.classes.get(&class)?;
        let at = meta.field_names[..meta.arity]
            .iter()
            .position(|f| f == name)?;
        let declared = self.class_param_tys.get(&class)?.get(at)?.as_deref()?;
        let declared = normalize_type(declared);
        let tparams = self
            .class_tparams
            .get(&class)
            .map_or(&[][..], Vec::as_slice);
        let args = self.instance_type_args(ty, &class)?;
        let open = type_words(&declared).iter().any(|w| tparams.contains(w));
        if open && args.len() != tparams.len() {
            return None;
        }
        let subst: Vec<_> = tparams.iter().cloned().zip(args).collect();
        Some(substitute_type(&declared, &subst))
    }

    /// Whether any implicit this call needs is AMBIGUOUS, and its message.
    ///
    /// Separated from [`Compiler::implicit_args`] because the two failures are
    /// not alike: nothing found is recoverable — the call may simply not have
    /// been an implicit one — while two candidates is a program error Scala
    /// reports, and silently falling back would pick one by declaration order.
    fn implicit_ambiguity(&self, name: &str, args: &[Expr], line: u32) -> Option<String> {
        let (params, sig, captured) = self.func_sig.get(name)?;
        let visible = params.len().checked_sub(*captured)?;
        let (args, _) = args.split_at(args.len().saturating_sub(*captured));
        let first = sig[..visible].iter().position(|p| p.implicit_clause)?;
        if args.len() != first {
            return None;
        }
        let subst = self.infer_type_args(name, args);
        for p in &sig[first..visible] {
            let ty = substitute_type(p.ty.as_deref()?, &subst);
            if let Err(e) = self.resolve_implicit(&ty, line) {
                if e.contains("ambiguous") {
                    return Some(e);
                }
            }
        }
        None
    }

    fn implicit_args(&self, name: &str, args: &[Expr]) -> Option<Vec<Expr>> {
        // A lifted `def`'s captures trail the written arguments.
        let (_, _, captured) = self.func_sig.get(name)?;
        let (written, captures) = args.split_at(args.len().saturating_sub(*captured));
        let mut filled = self.written_with_implicits(name, written)?;
        filled.extend_from_slice(captures);
        Some(filled)
    }

    fn written_with_implicits(&self, name: &str, args: &[Expr]) -> Option<Vec<Expr>> {
        let (params, sig, captured) = self.func_sig.get(name)?;
        let visible = params.len().checked_sub(*captured)?;
        let first = sig[..visible].iter().position(|p| p.implicit_clause)?;
        if let Some(aligned) = aligned_args(&sig[..visible], args) {
            return self.fill_instances(
                &sig[..visible],
                &aligned,
                &self.infer_type_args(name, &aligned),
            );
        }
        // The explicit clause may be written SHORT when its trailing parameters
        // carry defaults: `def use(x: Int = 1)(using c: Cf)` called `use()`
        // passes no argument at all. Each omitted position is spliced with its
        // default HERE, before the implicit argument is appended, so the
        // implicit still lands in its own slot — `adapt_args` fills by position
        // and would otherwise put the instance where `x` belongs. A position
        // with no default means this is a different call than the one being
        // filled, and it is left to the arity path.
        // A repeated parameter ends the explicit clause and takes any number of
        // arguments; a clause written out (`f(1, 2)(using s)`) is already there.
        let repeated = first.checked_sub(1).filter(|&i| sig[i].vararg);
        if args.len() > first {
            let needed = sig[visible - 1].ty.as_deref().map(base_type);
            let last = args.last().and_then(|a| self.static_type_name(a));
            if repeated.is_none() || last.map(|t| base_type(&t)) == needed {
                return None;
            }
        }
        let mut out = args.to_vec();
        for (i, p) in sig.iter().enumerate().take(first).skip(args.len()) {
            if repeated != Some(i) {
                out.push(p.default.clone()?);
            }
        }
        let subst = self.infer_type_args(name, args);
        for p in &sig[first..visible] {
            out.push(self.instance_for(&substitute_type(p.ty.as_deref()?, &subst))?);
        }
        Some(out)
    }

    /// `aligned` with each implicit position taken by its instance.
    fn fill_instances(
        &self,
        sig: &[ParamSig],
        aligned: &[Expr],
        subst: &[(String, String)],
    ) -> Option<Vec<Expr>> {
        sig.iter()
            .zip(aligned)
            .map(|(p, a)| {
                if p.implicit_clause {
                    self.instance_for(&substitute_type(p.ty.as_deref()?, subst))
                } else {
                    Some(a.clone())
                }
            })
            .collect()
    }

    /// The instance a `using` parameter of type `ty` is filled with. One this
    /// frontend cannot resolve is left for the ordinary arity path to report, so
    /// an unresolved implicit never becomes a guess. An AMBIGUOUS one is
    /// different and is raised by the caller.
    fn instance_for(&self, ty: &str) -> Option<Expr> {
        self.resolve_implicit(ty, 0)
            .ok()
            .or_else(|| library_instance(ty))
            .or_else(|| self.sole_instance(ty))
    }

    /// The signature key of the `def` that `call` — a call or bare name written
    /// with type arguments — invokes, and the call spelled out: `Monoid[A]` is
    /// the companion's `Monoid.apply`.
    fn typed_callee(&self, call: &Expr, line: u32) -> Option<(String, Expr)> {
        let member = |recv: &Expr, name: &str, args: &[Expr]| {
            let key = self.member_call_key(recv, name, false)?;
            let (recv, name) = (Box::new(recv.clone()), name.to_string());
            let args = args.to_vec();
            Some((
                key,
                Expr::Method {
                    recv,
                    name,
                    args,
                    line,
                },
            ))
        };
        Some(match call {
            Expr::Call { name, .. } if self.func_sig.contains_key(name) => {
                (name.clone(), call.clone())
            }
            Expr::Var(name) if self.func_sig.contains_key(name) => {
                let (name, args) = (name.clone(), Vec::new());
                (name.clone(), Expr::Call { name, args, line })
            }
            Expr::Call { name, args, .. } => member(&Expr::Var(name.clone()), "apply", args)?,
            Expr::Var(_) => member(call, "apply", &[])?,
            Expr::Method {
                recv, name, args, ..
            } => member(recv, name, args)?,
            _ => return None,
        })
    }

    /// The callee's type parameters bound to the type arguments written.
    fn written_type_args(&self, key: &str, targs: &str) -> Option<Vec<(String, String)>> {
        let targs = split_type_args(targs).into_iter().map(str::to_string);
        Some(
            self.func_type_params
                .get(key)?
                .iter()
                .cloned()
                .zip(targs)
                .collect(),
        )
    }

    /// The declared result type of a call written with type arguments.
    fn typed_call_result(&self, e: &Expr) -> Option<String> {
        let Expr::Call { name, args, line } = e else {
            return None;
        };
        let [call, Expr::Str(targs)] = args.as_slice() else {
            return None;
        };
        if name != crate::parser::TYPE_APPLY {
            return None;
        }
        if let Some(class) = self.constructed_class(call) {
            return Some(format!("{class}[{targs}]"));
        }
        let (key, _) = self.typed_callee(call, *line)?;
        let subst = self.written_type_args(&key, targs)?;
        Some(substitute_type(self.func_ret_ty.get(&key)?, &subst))
    }

    /// `P(1)("t")` / `new P(1)("t")` — a construction of a class whose primary
    /// constructor has several parameter lists: the later list is not an
    /// `apply` on the instance but the rest of the constructor call. Named, so
    /// that a first list short of its defaults stays aligned.
    fn constructed_with(&self, recv: &Expr, name: &str, later: &[Expr]) -> Option<Expr> {
        if name != "apply" {
            return None;
        }
        let mut joined = recv.clone();
        match &mut joined {
            Expr::Call { name, args, .. } if name == crate::parser::TYPE_APPLY => {
                args[0] = self.constructed_with(&args[0], "apply", later)?;
            }
            Expr::Call { name, args, .. } | Expr::New { name, args, .. } => {
                let first = *self.first_lists.get(name)?;
                let fields = self.classes.get(name)?.field_names.get(first..)?;
                args.extend(fields.iter().zip(later).map(|(f, a)| match a {
                    Expr::NamedArg { .. } => a.clone(),
                    _ => Expr::NamedArg {
                        name: f.clone(),
                        value: Box::new(a.clone()),
                    },
                }));
            }
            _ => return None,
        }
        Some(joined)
    }

    /// The class of the program that `call` constructs an instance of.
    fn constructed_class<'a>(&self, call: &'a Expr) -> Option<&'a str> {
        let (Expr::New { name, .. } | Expr::Call { name, .. }) = call else {
            return None;
        };
        let meta = self.classes.get(name)?;
        (meta.is_case || matches!(call, Expr::New { .. }) || !self.func_sig.contains_key(name))
            .then_some(name)
    }

    /// `call` with each argument typed as its parameter is under the type
    /// arguments written: the `1` of `id[Long](1)` is a `Long`.
    fn typed_arguments(&self, call: &Expr, targs: &str, line: u32) -> Expr {
        let mut call = call.clone();
        let mut names: &[String] = &[];
        let types: Vec<Option<String>> = if let Some(class) = self.constructed_class(&call) {
            names = self.classes.get(class).map_or(names, |m| &m.field_names);
            let tparams = self.class_tparams.get(class).cloned().unwrap_or_default();
            let targs = split_type_args(targs).into_iter().map(str::to_string);
            let subst: Vec<_> = tparams.into_iter().zip(targs).collect();
            let declared = self.class_param_tys.get(class).into_iter().flatten();
            declared
                .map(|t| t.as_deref().map(|t| substitute_type(t, &subst)))
                .collect()
        } else if let Some((key, _)) = self.typed_callee(&call, line) {
            let subst = self.written_type_args(&key, targs).unwrap_or_default();
            let (params, sig, _) = &self.func_sig[&key];
            names = params;
            sig.iter()
                .map(|p| p.ty.as_deref().map(|t| substitute_type(t, &subst)))
                .collect()
        } else {
            if let Expr::Method {
                recv, name, args, ..
            } = &mut call
            {
                let known = self.static_type_name(recv);
                if known.is_some_and(|t| !self.classes.contains_key(&base_type(&t))) {
                    let targs: Vec<String> = split_type_args(targs)
                        .into_iter()
                        .map(str::to_string)
                        .collect();
                    *args = library_args(name, &targs, std::mem::take(args));
                }
            }
            return call;
        };
        if let Expr::New { args, .. } | Expr::Call { args, .. } | Expr::Method { args, .. } =
            &mut call
        {
            for (i, arg) in args.iter_mut().enumerate() {
                let at = match arg {
                    Expr::NamedArg { name, .. } => names.iter().position(|n| n == name),
                    _ => Some(i),
                };
                if let Some(Some(ty)) = at.and_then(|at| types.get(at)) {
                    let e = expect(std::mem::replace(arg, Expr::Null), ty);
                    *arg = typed_literal(&e, Some(ty));
                }
            }
        }
        call
    }

    /// `call` with its implicit clause filled by the instances its written type
    /// arguments select: `Monoid[Int]` is `Monoid.apply(intMonoid)`. `None`
    /// when the callee declares no such clause, or an instance is not found.
    fn instance_call(&self, call: &Expr, targs: &str, line: u32) -> Option<Expr> {
        let (key, mut call) = self.typed_callee(call, line)?;
        let (Expr::Call { args, .. } | Expr::Method { args, .. }) = &mut call else {
            return None;
        };
        let (params, sig, captured) = self.func_sig.get(&key)?;
        let first = sig.iter().position(|p| p.implicit_clause)?;
        if let Some(aligned) = aligned_args(&sig[..params.len() - captured], args) {
            let subst = self.written_type_args(&key, targs)?;
            *args = self.fill_instances(sig, &aligned, &subst)?;
            return Some(call);
        }
        if args.len() != first {
            return None;
        }
        let subst = self.written_type_args(&key, targs)?;
        for p in &sig[first..params.len() - captured] {
            let ty = substitute_type(p.ty.as_deref()?, &subst);
            let found = self.resolve_implicit(&ty, line).ok();
            args.push(found.or_else(|| library_instance(&ty))?);
        }
        Some(call)
    }

    /// The call's arguments in parameter order, and which visible positions
    /// were filled from the parameter's DEFAULT rather than written.
    fn adapt_args(
        &self,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<(Vec<Expr>, Vec<usize>), String> {
        let filled = self.implicit_args(name, args);
        let supplied = filled.is_some();
        let args: &[Expr] = filled.as_deref().unwrap_or(args);
        let Some((params, sig, captured)) = self.func_sig.get(name) else {
            return Ok((args.to_vec(), Vec::new()));
        };
        // An argument reaching a parameter of a declared type is one of the two
        // points Scala inserts an implicit conversion. Applied HERE, before the
        // plain-signature shortcut below returns, and positionally — a named
        // argument is placed later and converted with the rest.
        let converted: Vec<Expr> = args
            .iter()
            .enumerate()
            .map(|(i, a)| match sig.get(i) {
                // A parameter typed by one of the callee's TYPE PARAMETERS is a
                // widening to `Any` as far as the box goes: `def f[T](x: T)`
                // called `f(5L)` receives a `java.lang.Long`.
                Some(p) if !p.vararg => {
                    let generic = p.ty.as_deref().is_some_and(|t| {
                        self.func_type_params
                            .get(name)
                            .is_some_and(|tps| tps.iter().any(|tp| tp == t.trim()))
                    });
                    let to = if generic {
                        Some("Any")
                    } else {
                        p.ty.as_deref()
                    };
                    self.converted(a, to).unwrap_or_else(|| match &p.ty {
                        Some(ty) if matches!(a, Expr::Lambda { .. }) && !p.by_name => {
                            let own = self.func_type_params.get(name);
                            let params = sig.iter().map(|p| p.ty.clone());
                            let subst = own.and_then(|own| self.solve(own, params, args));
                            let ty = substitute_type(ty, &subst.unwrap_or_default());
                            typed_literal(a, Some(&ty))
                        }
                        _ => a.clone(),
                    })
                }
                _ => a.clone(),
            })
            .collect();
        let args: &[Expr] = &converted;
        let plain = sig
            .iter()
            .all(|p| p.default.is_none() && !p.vararg && !p.by_name);
        let named_any = args.iter().any(|a| matches!(a, Expr::NamedArg { .. }));
        if plain && !named_any {
            return Ok((args.to_vec(), Vec::new()));
        }
        let mut defaulted = Vec::new();
        // Split off the capture arguments the resolver appended.
        let ncap = (*captured).min(args.len());
        let (written, caps) = args.split_at(args.len() - ncap);
        let visible = params.len() - captured;
        let (params, sig) = (&params[..visible], &sig[..visible]);
        let context = |p: &ParamSig| {
            crate::parser::context_function(p.ty.as_deref()?).map(|(t, r)| (t, r.to_string()))
        };

        let vararg_at = sig.iter().position(|p| p.vararg);
        let mut slots: Vec<Option<Expr>> = vec![None; visible];
        let mut rest: Vec<Expr> = Vec::new();
        let mut pos = 0usize;
        // The implicit clause after a repeated parameter is not more of it.
        let clause = match (supplied, vararg_at) {
            (true, Some(at)) => visible - at - 1,
            _ => 0,
        };
        let (written, implicits) = written.split_at(written.len() - clause);
        for (i, e) in (visible - clause..).zip(implicits) {
            slots[i] = Some(e.clone());
        }
        for a in written {
            match a {
                Expr::NamedArg { name: pn, value } => {
                    let Some(i) = params.iter().position(|p| p == pn) else {
                        return Err(format!(
                            "scalars: {name} has no parameter named `{pn}` (line {line})"
                        ));
                    };
                    if slots[i].is_some() {
                        return Err(format!(
                            "scalars: parameter `{pn}` of {name} is given twice (line {line})"
                        ));
                    }
                    slots[i] = Some((**value).clone());
                }
                _ if vararg_at == Some(pos) => rest.push(a.clone()),
                _ => {
                    if pos >= visible {
                        return Err(format!(
                            "scalars: too many arguments for {name} (line {line})"
                        ));
                    }
                    slots[pos] = Some(a.clone());
                    pos += 1;
                }
            }
        }

        let mut out = Vec::with_capacity(params.len() + ncap);
        for (i, p) in sig.iter().enumerate() {
            let e = if p.vararg {
                let rest = std::mem::take(&mut rest);
                // `f(xs: _*)` hands the sequence STRAIGHT to the repeated
                // parameter — the whole point of the spread is that `xs` is not
                // collected into a one-element `ArraySeq`. Scala allows it only
                // as the sole argument in that position.
                match spread_operand(&rest) {
                    Some(e) => e,
                    None => {
                        let own = self.func_type_params.get(name);
                        repeated(rest, p.ty.as_deref(), own.map_or(&[][..], Vec::as_slice))
                    }
                }
            } else {
                let written = slots[i].take();
                if written.is_none() && p.default.is_some() {
                    defaulted.push(i);
                }
                match written.or_else(|| p.default.clone()) {
                    Some(e) => e,
                    None => {
                        return Err(format!(
                            "scalars: missing argument for parameter `{}` of {name} (line {line})",
                            params[i]
                        ))
                    }
                }
            };
            out.push(if let Some((types, _)) = context(p) {
                let subst = self.infer_type_args(name, args);
                let types: Vec<String> = types.iter().map(|t| substitute_type(t, &subst)).collect();
                crate::parser::context_closure(&types, e)
            } else if p.by_name {
                Expr::Lambda {
                    params: Vec::new(),
                    body: Box::new(e),
                    partial: false,
                }
            } else {
                e
            });
        }
        out.extend_from_slice(caps);
        Ok((out, defaulted))
    }

    /// A call whose spliced DEFAULTS read the callee's own earlier parameters
    /// (`def f(a: Int, b: Int = a * 2)`), rebuilt so they can.
    ///
    /// A default is evaluated by Scala inside the callee's parameter scope:
    /// `b`'s default sees `a`. Splicing it at the call site would read
    /// whatever `a` means THERE — an unrelated caller binding, or nothing. So
    /// the written arguments are evaluated first, left to right, as the
    /// arguments of a function literal whose parameters carry the callee's
    /// parameter names; inside it each defaulted parameter is bound in order
    /// (a later default sees an earlier defaulted one too), and the call is
    /// made on those names. `make_call` builds the call from the final
    /// argument list; `prefix` is evaluated ahead of the written arguments and
    /// bound to `$recv` (a method call's receiver), so it still runs first.
    ///
    /// A method's default that reads a member of its owner binds that member
    /// from `$recv` first, as the callee's own `this.member`.
    ///
    /// `None` when no default mentions a parameter or member — the plain
    /// splice is then already correct — and for a callee with a by-name or repeated parameter,
    /// whose arguments are not plain values to bind.
    /// Whether `owner` (a class, or an object under its internal name) declares
    /// a field or member `def` called `name`.
    fn owner_has_member(&self, owner: &str, name: &str) -> bool {
        if let Some(meta) = self.classes.get(owner) {
            return meta.field_names.iter().any(|f| f == name) || meta.responds.contains(name);
        }
        self.objects
            .get(owner)
            .is_some_and(|m| m.vals.contains(name) || m.methods.contains(name))
    }

    fn rebind_defaults(
        &self,
        key: &str,
        adapted: &[Expr],
        defaulted: &[usize],
        prefix: Option<&Expr>,
        make_call: impl Fn(Vec<Expr>) -> Expr,
    ) -> Option<Expr> {
        let (params, sig, captured) = self.func_sig.get(key)?;
        let visible = params.len() - captured;
        if sig.iter().any(|p| p.by_name || p.vararg) {
            return None;
        }
        let free: Vec<String> = defaulted
            .iter()
            .filter_map(|&i| sig[i].default.as_ref())
            .flat_map(|d| free_vars(&[], d))
            .collect();
        // A METHOD's default may also read a member of its owner (`def h(x: Int
        // = base)`), which is `this.base` there and nothing at the call site.
        let members: Vec<String> = match (prefix, key.rsplit_once('$')) {
            (Some(_), Some((owner, _))) => free
                .iter()
                .filter(|v| !params[..visible].contains(v) && self.owner_has_member(owner, v))
                .cloned()
                .collect(),
            _ => Vec::new(),
        };
        if members.is_empty() && !free.iter().any(|v| params[..visible].contains(v)) {
            return None;
        }
        let mut lam_params = Vec::new();
        let mut lam_args = Vec::new();
        if let Some(r) = prefix {
            lam_params.push("$recv".to_string());
            lam_args.push(r.clone());
        }
        let mut body: Vec<Stmt> = members
            .iter()
            .map(|m| Stmt {
                line: 0,
                kind: StmtKind::Local {
                    is_val: true,
                    is_lazy: false,
                    ty: None,
                    name: m.clone(),
                    init: Some(Expr::Method {
                        recv: Box::new(Expr::Var("$recv".to_string())),
                        name: m.clone(),
                        args: Vec::new(),
                        line: 0,
                    }),
                },
            })
            .collect();
        for (i, p) in params[..visible].iter().enumerate() {
            if defaulted.contains(&i) {
                body.push(Stmt {
                    line: 0,
                    kind: StmtKind::Local {
                        is_val: true,
                        is_lazy: false,
                        ty: sig[i].ty.clone(),
                        name: p.clone(),
                        init: Some(adapted[i].clone()),
                    },
                });
            } else {
                lam_params.push(p.clone());
                lam_args.push(adapted[i].clone());
            }
        }
        let mut call_args: Vec<Expr> = params[..visible]
            .iter()
            .map(|p| Expr::Var(p.clone()))
            .collect();
        call_args.extend_from_slice(&adapted[visible..]);
        body.push(Stmt {
            line: 0,
            kind: StmtKind::Expr(make_call(call_args)),
        });
        Some(Expr::Method {
            recv: Box::new(Expr::Lambda {
                params: lam_params,
                body: Box::new(Expr::Block(body)),
                partial: false,
            }),
            name: "apply".to_string(),
            args: lam_args,
            line: 0,
        })
    }

    /// Lower `new <BuiltinThrowable>([message[, cause]])` to the [`EXC_NEW`]
    /// builtin. The JVM's `Throwable` constructors this models are the no-arg
    /// one (whose `getMessage` is `null`), the single-`String` one, and — for the
    /// classes that declare them (`host::throwable_takes_cause`) — `(Throwable)`
    /// and `(String, Throwable)`.
    ///
    /// [`EXC_NEW`]: crate::host::EXC_NEW
    fn construct_throwable(
        &mut self,
        name: &str,
        fqn: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<(), String> {
        let max = if crate::host::throwable_takes_cause(fqn) {
            2
        } else {
            1
        };
        if args.len() > max {
            return Err(format!(
                "scalars: {name} takes 0 to {max} constructor argument(s), found {} (line {line})",
                args.len()
            ));
        }
        let c = self.b.add_constant(Value::str(fqn.to_string()));
        self.b.emit(Op::LoadConst(c), line);
        if args.is_empty() {
            self.b.emit(Op::LoadUndef, line);
        }
        for a in args {
            self.expr(a)?;
        }
        let argc = 1 + args.len().max(1) as u8;
        self.b
            .emit(Op::CallBuiltin(crate::host::EXC_NEW, argc), line);
        Ok(())
    }

    /// Emit one [`crate::host::TYPE_REG`] call: publish a declared type's
    /// supertype list and primary-constructor arity to the runtime. Leaves
    /// nothing on the stack.
    fn emit_type_reg(&mut self, name: &str, supers_csv: &str, arity: usize, prefix: &str) {
        let n = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(n), 0);
        let s = self.b.add_constant(Value::str(supers_csv.to_string()));
        self.b.emit(Op::LoadConst(s), 0);
        self.b.emit(Op::LoadInt(arity as i64), 0);
        let p = self.b.add_constant(Value::str(prefix.to_string()));
        self.b.emit(Op::LoadConst(p), 0);
        self.b.emit(Op::CallBuiltin(crate::host::TYPE_REG, 4), 0);
        self.b.emit(Op::Pop, 0);
    }

    /// Emit "construct a built-in throwable and raise it", leaving nothing on
    /// the stack. Used for runtime checks the compiler plants itself (the range
    /// step-zero guard) rather than for a user's `throw`.
    fn emit_throwable(&mut self, fqn: &str, msg: &str) {
        let c = self.b.add_constant(Value::str(fqn.to_string()));
        self.b.emit(Op::LoadConst(c), 0);
        let m = self.b.add_constant(Value::str(msg.to_string()));
        self.b.emit(Op::LoadConst(m), 0);
        self.b.emit(Op::CallBuiltin(crate::host::EXC_NEW, 2), 0);
        self.b.emit(Op::CallBuiltin(crate::host::EXC_THROW, 1), 0);
        self.b.emit(Op::Pop, 0);
    }

    /// The declared-type conversion of a `copy` argument: the named (or, for a
    /// statically known class, positional) constructor parameter's.
    ///
    /// When the receiver's class is not known statically (`es.map(_.copy(sal =
    /// 0))`), the name alone decides it only when it is unambiguous: every
    /// `case class` declaring a parameter of that name agrees on its conversion.
    /// Otherwise the value goes as is — the one case left unconverted.
    fn copy_param_conv(
        &self,
        class: Option<&str>,
        named: Option<&str>,
        pos: usize,
    ) -> Option<Conv> {
        if let Some(meta) = class.and_then(|c| self.classes.get(c)) {
            let field = match named {
                Some(n) => n.to_string(),
                None => meta.field_names.get(pos)?.clone(),
            };
            return meta.field_convs.get(&field).cloned();
        }
        let field = named?;
        let mut found: Option<Option<Conv>> = None;
        for meta in self.classes.values().filter(|m| m.is_case) {
            if !meta.field_names.iter().any(|f| f == field) {
                continue;
            }
            let c = meta.field_convs.get(field).cloned();
            match &found {
                None => found = Some(c),
                Some(prev) if *prev == c => {}
                Some(_) => return None,
            }
        }
        found.flatten()
    }

    /// Lower `recv.copy(updates)` — clone `recv`'s record with the named
    /// (`field = e`) or positional updates applied, via the [`OBJ_COPY`] builtin.
    fn copy_expr(
        &mut self,
        recv: &Expr,
        updates: &[(Option<String>, Expr)],
        line: u32,
    ) -> Result<(), String> {
        self.expr(recv)?;
        // Spec CSV: a field name for a named update, `#index` for a positional one.
        let spec = updates
            .iter()
            .enumerate()
            .map(|(i, (named, _))| named.clone().unwrap_or_else(|| format!("#{i}")))
            .collect::<Vec<_>>()
            .join(",");
        let sc = self.b.add_constant(Value::str(spec));
        self.b.emit(Op::LoadConst(sc), line);
        let known = self.class_of(recv);
        for (i, (named, val)) in updates.iter().enumerate() {
            self.expr(val)?;
            // A `copy` argument converts to its parameter's declared type, as
            // the constructor's does: `e.copy(sal = 0)` on `sal: Double` holds
            // `0.0`.
            if let Some(c) = self.copy_param_conv(known.as_deref(), named.as_deref(), i) {
                self.emit_conv(&c, line);
            }
        }
        self.b.emit(
            Op::CallBuiltin(crate::host::OBJ_COPY, updates.len() as u8 + 2),
            line,
        );
        Ok(())
    }

    /// Lower a method call, then wrap the result back to 32 bits when it is an
    /// `Int` that could have left the range. Split from [`Self::method_inner`] so
    /// the narrowing covers EVERY lowering path — the math builtin, the operator
    /// spellings, and the generic `SMETHOD` fallback all funnel through here.
    fn method(&mut self, recv: &Expr, name: &str, args: &[Expr], line: u32) -> Result<(), String> {
        if let Some(e) = self.sorted_view_rejection(recv, name, args.len(), line) {
            return Err(e);
        }
        if let (Expr::Var(v), "++=" | "--=", [arg]) = (recv, name, args) {
            let bound = self.scope.as_ref().is_some_and(|s| s.slots.contains_key(v))
                || self.global_binds.contains(v);
            if bound && self.vals.get(v) != Some(&true) {
                return self.var_bulk_assign(v, name, arg, line);
            }
        }
        // `p.copy(age = 3)("w")`: the class's second parameter list.
        if let (Expr::Copy { recv, updates, .. }, "apply") = (recv, name) {
            let rest = self.class_of(recv).and_then(|class| {
                let first = *self.first_lists.get(&class)?;
                let meta = self.classes.get(&class)?;
                Some(meta.field_names[first..meta.arity].to_vec())
            });
            if let Some(rest) = rest {
                let second = rest.into_iter().map(Some).zip(args.iter().cloned());
                return self.expr(&Expr::Copy {
                    recv: recv.clone(),
                    updates: updates.iter().cloned().chain(second).collect(),
                    line,
                });
            }
        }
        // `StringContext(…).f(args…)` — the `f` interpolator, which Scala
        // expands at compile time and so only on a literal `StringContext`.
        if name == "f" && self.static_type_name(recv).as_deref() == Some("StringContext") {
            let parts: Option<Vec<String>> = match recv {
                Expr::Call { args: ps, .. } => ps
                    .iter()
                    .map(|p| match p {
                        Expr::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect(),
                _ => None,
            };
            let Some(parts) = parts else {
                return Err(format!(
                    "scalars: Expected statically known StringContext (line {line})"
                ));
            };
            let e = string_context_f(&parts, args, line)?;
            return self.expr(&e);
        }
        if matches!(recv, Expr::Var(v) if v == "Function") && !self.objects.contains_key("Function")
        {
            if let Some(f) = function_combinator(name, args, line) {
                // The parser folds a trailing application into the same
                // argument list: `Function.tupled(f)((1, 2))` arrives as
                // `(f, (1, 2))`, so whatever follows the combinator's own
                // argument applies the function it builds.
                return match &args[1..] {
                    [] => self.expr(&f),
                    rest => self.method(&f, "apply", rest, line),
                };
            }
        }
        // `this.h` / `this.v` / `this.f(x)` inside the entry object names the
        // entry's own member, which is lowered as the bare name. Only a member
        // of `Any` (`getClass`, `toString`, …) is a call on the singleton.
        if matches!(recv, Expr::Var(v) if v == "this")
            && self.entry_receiver().is_some()
            && !matches!(
                name,
                "getClass" | "toString" | "hashCode" | "equals" | "==" | "!=" | "eq" | "ne"
            )
        {
            return if args.is_empty() {
                self.expr(&Expr::Var(name.to_string()))
            } else {
                self.call(name, args, line)
            };
        }
        // `buf.append(xs: _*)`, `q.enqueue(xs: _*)` — a spread into a library
        // collection's varargs method is that collection's bulk form taking the
        // sequence itself. Only when no class or object in the program declares a
        // method of the name, which would own the repeated parameter.
        if let Some((bulk, spread)) = self.library_spread(name, args) {
            return self.method(recv, bulk, &spread, line);
        }
        if let Some(joined) = self.constructed_with(recv, name, args) {
            return self.expr(&joined);
        }
        // `MathContext.DECIMAL32` / `DECIMAL64` / `DECIMAL128` / `UNLIMITED`.
        let math_ctx = match recv {
            Expr::Var(n) => {
                n == "MathContext" && self.is_library_name(n) && !self.vals.contains_key(n)
            }
            Expr::Method {
                recv: pkg,
                name: n,
                args: a,
                ..
            } => n == "MathContext" && a.is_empty() && is_package_path(pkg, &["java", "math"]),
            _ => false,
        };
        if math_ctx && args.is_empty() {
            let (precision, mode) = match name {
                "DECIMAL32" => (7, "HALF_EVEN"),
                "DECIMAL64" => (16, "HALF_EVEN"),
                "DECIMAL128" => (34, "HALF_EVEN"),
                "UNLIMITED" => (0, "HALF_UP"),
                _ => (-1, ""),
            };
            if precision >= 0 {
                self.b.emit(Op::LoadInt(precision), line);
                let k = self.b.add_constant(Value::str(mode.to_string()));
                self.b.emit(Op::LoadConst(k), line);
                self.b.emit(Op::CallBuiltin(crate::host::MATH_CTX, 2), line);
                return Ok(());
            }
        }
        // `java.util.Comparator.naturalOrder()` / `reverseOrder()` — the natural
        // `Ordering` and its reverse, which every comparator-taking member here
        // accepts.
        let comparator = match recv {
            Expr::Var(n) => {
                n == "Comparator"
                    && self.is_library_name(n)
                    && !self.vals.contains_key(n)
                    && self
                        .imports
                        .get(n)
                        .is_some_and(|p| p.join(".") == "java.util.Comparator")
            }
            Expr::Method {
                recv: pkg,
                name: n,
                args: a,
                ..
            } => n == "Comparator" && a.is_empty() && is_package_path(pkg, &["java", "util"]),
            _ => false,
        };
        if comparator && args.is_empty() && matches!(name, "naturalOrder" | "reverseOrder") {
            let natural = Expr::Method {
                recv: Box::new(Expr::Var("Ordering".to_string())),
                name: "Int".to_string(),
                args: Vec::new(),
                line,
            };
            let ord = if name == "reverseOrder" {
                Expr::Method {
                    recv: Box::new(natural),
                    name: "reverse".to_string(),
                    args: Vec::new(),
                    line,
                }
            } else {
                natural
            };
            return self.expr(&ord);
        }
        // `java.util.stream.Stream.of(a, b, …)` — an object stream over the
        // arguments. Only the Java class: a bare `Stream` is Scala's.
        let java_stream = match recv {
            Expr::Var(n) => {
                n == "Stream"
                    && !self.vals.contains_key(n)
                    && self
                        .imports
                        .get(n)
                        .is_some_and(|p| p.join(".") == "java.util.stream.Stream")
            }
            Expr::Method {
                recv: pkg,
                name: n,
                args: a,
                ..
            } => n == "Stream" && a.is_empty() && is_package_path(pkg, &["java", "util", "stream"]),
            _ => false,
        };
        if java_stream && name == "of" {
            for a in args {
                self.expr(a)?;
            }
            let argc = u8::try_from(args.len())
                .map_err(|_| format!("scalars: too many arguments on line {line}"))?;
            self.b
                .emit(Op::CallBuiltin(crate::host::STREAM_OF, argc), line);
            return Ok(());
        }
        // `IntStream`/`LongStream`/`DoubleStream` factories (`range`,
        // `rangeClosed`, `of`, `iterate`, `empty`), and `Stream.iterate`/`empty`.
        let java_class = |c: &str| match recv {
            Expr::Var(n) => {
                n == c
                    && !self.vals.contains_key(n)
                    && self
                        .imports
                        .get(n)
                        .is_some_and(|p| p.join(".") == format!("java.util.stream.{c}"))
            }
            Expr::Method {
                recv: pkg,
                name: n,
                args: a,
                ..
            } => n == c && a.is_empty() && is_package_path(pkg, &["java", "util", "stream"]),
            _ => false,
        };
        let factory_class = ["IntStream", "LongStream", "DoubleStream", "Stream"]
            .into_iter()
            .find(|c| java_class(c));
        // `java.util.List.of(…)` — an immutable `java.util.List`.
        if name == "of"
            && matches!(recv, Expr::Method { recv: pkg, name: n, args: a, .. }
                if n == "List" && a.is_empty() && is_package_path(pkg, &["java", "util"]))
        {
            for a in args {
                self.expr(a)?;
            }
            let k = self.b.add_constant(Value::str("JList.of".to_string()));
            self.b.emit(Op::LoadConst(k), line);
            let argc = u8::try_from(args.len() + 1)
                .map_err(|_| format!("scalars: too many arguments on line {line}"))?;
            self.b
                .emit(Op::CallBuiltin(crate::host::STREAM_FACTORY, argc), line);
            return Ok(());
        }
        if let Some(class) = factory_class {
            if matches!(
                name,
                "range" | "rangeClosed" | "of" | "iterate" | "empty" | "generate" | "concat"
            ) {
                for a in args {
                    self.expr(a)?;
                }
                let k = self.b.add_constant(Value::str(format!("{class}.{name}")));
                self.b.emit(Op::LoadConst(k), line);
                let argc = u8::try_from(args.len() + 1)
                    .map_err(|_| format!("scalars: too many arguments on line {line}"))?;
                self.b
                    .emit(Op::CallBuiltin(crate::host::STREAM_FACTORY, argc), line);
                return Ok(());
            }
        }
        // `Collectors.toList()` / `java.util.stream.Collectors.joining(", ")` —
        // the JDK collector factories a stream's `collect` takes.
        let collectors = match recv {
            Expr::Var(n) => {
                n == "Collectors" && self.is_library_name(n) && !self.vals.contains_key(n)
            }
            Expr::Method {
                recv: pkg,
                name: n,
                args: a,
                ..
            } => {
                n == "Collectors"
                    && a.is_empty()
                    && is_package_path(pkg, &["java", "util", "stream"])
            }
            _ => false,
        };
        // `StandardCharsets.UTF_8` — a `java.nio.charset.Charset`, carried as its
        // canonical name (which is also what it prints as).
        let charsets = match recv {
            Expr::Var(n) => {
                n == "StandardCharsets" && self.is_library_name(n) && !self.vals.contains_key(n)
            }
            Expr::Method {
                recv: pkg,
                name: n,
                args: a,
                ..
            } => {
                n == "StandardCharsets"
                    && a.is_empty()
                    && is_package_path(pkg, &["java", "nio", "charset"])
            }
            _ => false,
        };
        if charsets && args.is_empty() {
            let k = self.b.add_constant(Value::str(name.replace('_', "-")));
            self.b.emit(Op::LoadConst(k), line);
            return Ok(());
        }
        // `java.util.Arrays.sort(a)` / `Collections.reverse(l)` — the static
        // members of the two `java.util` utility classes, named in full or
        // imported.
        let java_util_class =
            ["Arrays", "Collections", "Locale"]
                .into_iter()
                .find(|c| match recv {
                    Expr::Var(n) => {
                        n == c
                            && self.is_library_name(n)
                            && !self.vals.contains_key(n)
                            && self
                                .imports
                                .get(n)
                                .is_some_and(|p| p.join(".") == format!("java.util.{c}"))
                    }
                    Expr::Method {
                        recv: pkg,
                        name: n,
                        args: a,
                        ..
                    } => n == c && a.is_empty() && is_package_path(pkg, &["java", "util"]),
                    _ => false,
                });
        if let Some(class) = java_util_class {
            if class == "Arrays" {
                if let Some(e) = self.arrays_overload_error(name, args, line) {
                    return Err(e);
                }
            }
            for a in args {
                self.expr(a)?;
            }
            let k = self.b.add_constant(Value::str(format!("{class}.{name}")));
            self.b.emit(Op::LoadConst(k), line);
            let argc = u8::try_from(args.len() + 1)
                .map_err(|_| format!("scalars: too many arguments on line {line}"))?;
            self.b
                .emit(Op::CallBuiltin(crate::host::JAVA_STATIC, argc), line);
            return Ok(());
        }
        if collectors {
            for a in args {
                self.expr(a)?;
            }
            let k = self.b.add_constant(Value::str(name.to_string()));
            self.b.emit(Op::LoadConst(k), line);
            let argc = u8::try_from(args.len() + 1)
                .map_err(|_| format!("scalars: too many arguments on line {line}"))?;
            self.b
                .emit(Op::CallBuiltin(crate::host::COLLECTOR, argc), line);
            return Ok(());
        }
        // `list.remove(Integer.valueOf(x))` — Java's `remove(Object)` overload,
        // chosen by the BOXED argument, where `remove(0)` is `remove(int index)`.
        if name == "remove"
            && args.len() == 1
            && matches!(&args[0], Expr::Method { recv: m, name: v, .. }
                if v == "valueOf" && boxed_module(m).is_some_and(|b| b.starts_with("java.")))
        {
            return self.emit_smethod(recv, "remove$object", args, line);
        }
        // `a.equals(b)` is `Object.equals(Object)`: both sides are BOXED, and
        // boxes of different classes are unequal (`7L.equals(7)` is false, where
        // `==` is numeric). Widened here so the host sees both boxes.
        if name == "equals"
            && args.len() == 1
            && !self.method_index.contains_key(name)
            && (self.any_box(recv).is_some() || self.any_box(&args[0]).is_some())
        {
            let w = |e: &Expr| self.widened(e, "Any").unwrap_or_else(|| e.clone());
            let (r, a) = (w(recv), w(&args[0]));
            if (&r, &a) != (recv, &args[0]) {
                return self.method(&r, name, &[a], line);
            }
        }
        // `s.toList(1)` / `xs.reverse(0)` — a PARAMETERLESS library member
        // followed by an argument list is that member's result APPLIED to it.
        // Only the members that take no implicit clause either, since there the
        // argument would be the implicit (`xs.sorted(ord)`).
        const NILADIC_THEN_APPLY: &[&str] = &[
            "toList",
            "toSeq",
            "toIndexedSeq",
            "toVector",
            "toBuffer",
            "reverse",
            "distinct",
            "tail",
            "init",
        ];
        // A capitalized bare name is a module (`Integer.reverse(1)` is the
        // static), not a value.
        let module = boxed_module(recv).is_some()
            || matches!(recv, Expr::Var(n) if n.starts_with(|c: char| c.is_ascii_uppercase())
                && !self.vals.contains_key(n));
        if args.len() == 1
            && NILADIC_THEN_APPLY.contains(&name)
            && !module
            && !self.method_index.contains_key(name)
            && !self.extensions.iter().any(|(_, m, _)| m == name)
            && !self.objects.values().any(|o| o.methods.contains(name))
        {
            let member = Expr::Method {
                recv: Box::new(recv.clone()),
                name: name.to_string(),
                args: Vec::new(),
                line,
            };
            return self.method(&member, "apply", args, line);
        }
        if let Some(e) = self.console_print(recv, name, args, line) {
            return self.expr(&e);
        }
        if let Some(member) = self.system_member(recv, name) {
            for a in args {
                self.expr(a)?;
            }
            let nc = self.b.add_constant(Value::str(member));
            self.b.emit(Op::LoadConst(nc), line);
            self.b.emit(
                Op::CallBuiltin(crate::host::BOXED, args.len() as u8 + 1),
                line,
            );
            return Ok(());
        }
        if name == "exit" && args.len() == 1 && self.is_exit_owner(recv) {
            self.expr(&args[0])?;
            self.b.emit(Op::CallBuiltin(crate::host::SYS_EXIT, 1), line);
            return Ok(());
        }
        if STDIN_MEMBERS.contains(&name) && self.is_stdin(recv) {
            return self.stdin_read(name, args, line);
        }
        // `sys.error(msg)` is `throw new RuntimeException(msg)`.
        if args.len() == 1 && name == "error" && matches!(recv, Expr::Var(s) if s == "sys") {
            return self.expr(&Expr::Throw {
                value: Box::new(Expr::New {
                    name: "RuntimeException".to_string(),
                    args: args.to_vec(),
                    line,
                }),
                line,
            });
        }
        // `RoundingMode.HALF_UP` / `BigDecimal.RoundingMode.HALF_UP` — the mode is
        // its own name, which is what `setScale` reads it back as.
        if args.is_empty() && crate::bigdec::Round::parse(name).is_some() {
            let is_rounding_mode = match recv {
                Expr::Var(r) => r == "RoundingMode",
                Expr::Method {
                    recv: outer,
                    name: inner,
                    ..
                } => {
                    inner == "RoundingMode"
                        && matches!(outer.as_ref(), Expr::Var(b) if b == "BigDecimal")
                }
                _ => false,
            };
            if is_rounding_mode {
                return self.expr(&Expr::Str(name.to_string()));
            }
        }
        // `Outer.Inner` — a type declared inside an `object` is in the one flat
        // namespace, so selecting it through its enclosing object names it.
        // Only a name the object does not itself declare as a member.
        if let Expr::Var(o) = recv {
            if let Some(meta) = self.objects.get(o) {
                let member = meta.methods.contains(name) || meta.vals.contains(name);
                let inner_type = self.classes.contains_key(name) || self.objects.contains_key(name);
                if !member && inner_type && name.chars().next().is_some_and(char::is_uppercase) {
                    let inner = if args.is_empty() && self.objects.contains_key(name) {
                        Expr::Var(name.to_string())
                    } else {
                        Expr::Call {
                            name: name.to_string(),
                            args: args.to_vec(),
                            line,
                        }
                    };
                    return self.expr(&inner);
                }
            }
        }
        // `Outer.Inner.m(…)`: the receiver is itself `Outer.Inner`.
        if let Expr::Method {
            recv: outer,
            name: inner,
            args: inner_args,
            ..
        } = recv
        {
            if let Expr::Var(o) = outer.as_ref() {
                if inner_args.is_empty()
                    && self.objects.contains_key(o)
                    && self.objects.contains_key(inner)
                    && !self.objects[o].methods.contains(inner)
                    && !self.objects[o].vals.contains(inner)
                {
                    return self.method(&Expr::Var(inner.clone()), name, args, line);
                }
            }
        }
        // `use(3)(g)` / `use(3) { g }` — one clause of a curried `def`.
        if let Some(call) = self.uncurry(recv, name, args, line) {
            return self.expr(&call);
        }
        // `Pt.m(…)` — a member of the class's companion object.
        if let Some(obj) = self.companion_member(recv, name) {
            return self.method(&Expr::Var(obj), name, args, line);
        }
        let named = args.iter().any(|a| matches!(a, Expr::NamedArg { .. }));
        if let Some(key) = self.member_call_key(recv, name, named) {
            if let Some(r) = self.adapt_member_call(&key, recv, name, args, line) {
                return r;
            }
        }
        // `Option.empty` / `Option.when(c)(v)` / `Option.unless(c)(v)`, unless
        // the program binds `Option` itself.
        if !self.classes.contains_key("Option") && !self.objects.contains_key("Option") {
            if let Some(e) = option_companion(recv, name, args, line) {
                return self.expr(&e);
            }
        }
        // The three methods that observe a receiver's TYPE rather than its
        // value, on a receiver the analysis proved is a `Float`. All three would
        // otherwise read the one runtime representation and answer for a
        // `Double`: `0.1f.toString` is `0.1` (not `0.10000000149011612`),
        // `(1.1f).getClass` is `float` (not `double`), and `3.0f.hashCode` is
        // 1077936128 (not 1074266112).
        if args.is_empty() && self.num_ty(recv) == NumTy::Float32 {
            let id = match name {
                "toString" => Some(crate::host::SF32_STR),
                "getClass" => Some(crate::host::SF32_CLASS),
                "hashCode" => Some(crate::host::SF32_HASH),
                _ => None,
            };
            if let Some(id) = id {
                self.expr(recv)?;
                self.b.emit(Op::CallBuiltin(id, 1), line);
                return Ok(());
            }
        }
        // The arithmetic operators in their METHOD spelling — `a.+(b)`, `a / b`
        // written as `a./(b)`. They are the same operation as the binary form
        // and take the same 32-bit path; without this they dispatched to the
        // host's `Double` arithmetic and rounded once too few times.
        if args.len() == 1 {
            if let Some(bop) = operator_binop(name) {
                if self.num_ty(recv).combine(self.num_ty(&args[0])) == NumTy::Float32 {
                    self.expr(recv)?;
                    self.expr(&args[0])?;
                    self.emit_f32_arith(bop, line);
                    return Ok(());
                }
            }
        }
        // `LazyList` factories. `iterate` is curried (`LazyList.iterate(1)(f)`),
        // so its second clause arrives as an `apply` on the first.
        if let Some(e) = self.lazylist_factory(recv, name, args, line) {
            return self.expr(&e);
        }
        if let Some(e) = self.iterator_factory(recv, name, args, line) {
            return self.expr(&e);
        }
        // An `extension` method, selected on the RECEIVER's static type. A real
        // MEMBER wins — Scala warns that a colliding extension "will never be
        // selected from type C" — so a user class that responds to the name is
        // left to its own dispatch.
        if let Some(e) = self.typeclass_extension(recv, name, args, line) {
            return self.expr(&e);
        }
        if let Some(f) = self.extension_for(recv, name) {
            let mut full = vec![recv.clone()];
            full.extend_from_slice(args);
            return self.call(&f, &full, line);
        }
        if let Some(e) = self.extension_by_runtime_type(recv, name, args, line) {
            return self.expr(&e);
        }
        // A METHOD used as a VALUE — `xs.map(o.f)`. Eta-expansion, the same
        // rewrite `var_ref` gives a bare `def` name, and it has to come after
        // every rule above that reads a receiver of its own: those all name
        // arity-0 members or built-ins, which this declines.
        if let Some(eta) = self.method_value(recv, name, args) {
            return self.expr(&eta);
        }
        let w = self.method_width(recv, name, args);
        // A lambda argument's parameters are typed by the traversal, so the
        // widths are decided HERE — the lambda body itself is compiled much
        // later, out of a queue, with no memory of the call it came from. Saved
        // and restored so `xs.map(x => ys.filter(y => …))` gives each body its
        // own element type instead of the innermost winning both.
        let typed_args = self.fold_branches(recv, name, args).or_else(|| {
            let of = self.shape(recv)?;
            self.member_literals(&of, name, args)
                .or_else(|| self.stored(recv, name, args))
        });
        let args = typed_args.as_deref().unwrap_or(args);
        let mut pw = self.lambda_widths(recv, name, args);
        if pw.is_empty() {
            let widths = self.traversal_param_widths(recv, name, args);
            pw = widths.into_iter().map(Width::num).collect();
        }
        let saved = std::mem::replace(&mut self.lambda_param_widths, pw);
        let r = self.method_inner(recv, name, args, line);
        self.lambda_param_widths = saved;
        r?;
        if NARROW_AFTER_METHODS.contains(&name) {
            self.narrow(w, line);
        }
        Ok(())
    }

    /// The eta-expansion of a method used as a VALUE — `xs.map(o.f)`,
    /// `xs.map(k.f)`, `val h = k.f _` — into the lambda `($eta0, …) =>
    /// recv.f($eta0, …)`. `None` when the reference is an ordinary call.
    ///
    /// The counterpart for a bare `def` name has always existed (see
    /// [`Compiler::var_ref`]); the qualified form had not, and it is not a
    /// refusal — the receiver was pushed as the method's ARGUMENT, so
    /// `List(1, 2).map(O.f)` where `def f(x: Int) = x * 2` reported
    /// `operator Mul is not defined for operands List(1, 2) and 2`, a message
    /// about the wrong program entirely.
    ///
    /// The RECEIVER is evaluated ONCE, where the method value is written, and
    /// the closure holds that value — which is why the expansion binds it in a
    /// block rather than closing over the expression that named it. Measured
    /// against the reference: `var o = new Kl(1); val g = o.f _; o = new
    /// Kl(100); g(0)` answers `1`, not `100`, and `run((new Kl(2)).f, xs)`
    /// constructs one `Kl` rather than one per element.
    ///
    /// One restriction, because the alternative is a wrong answer rather than an
    /// error: the method name must declare a single arity. Which overload a
    /// method value denotes is decided by the expected function type, which this
    /// frontend does not model, so guessing would silently pick one.
    ///
    /// Two receivers it cannot answer for, both because the ARITY is not
    /// knowable from them. A BUILT-IN receiver's method arities live in the
    /// host's dispatch rather than in a table, so `xs.map(s.charAt)` is still
    /// refused; and so is a receiver whose static class this frontend cannot
    /// name — a lambda parameter, whose width analysis carries a numeric type
    /// but no element CLASS, so `ts.map(t => xs.map(t.f))` over a `List[Tr]`
    /// takes the ordinary path.
    fn method_value(&mut self, recv: &Expr, name: &str, args: &[Expr]) -> Option<Expr> {
        if !args.is_empty() {
            return None;
        }
        // A library type-class instance's member (`n.plus` on a `Numeric[A]`).
        let typeclass = self.static_type_name(recv).is_some_and(|t| {
            matches!(
                base_type(&normalize_type(&t)).as_str(),
                "Numeric" | "Integral" | "Fractional" | "scala.math.Numeric"
            )
        });
        let arity = if typeclass {
            numeric_member_arity(name)?
        } else {
            let owner = match recv {
                Expr::Var(o) if self.objects.contains_key(o) => o.clone(),
                _ => self.class_of(recv)?,
            };
            // A binding's recorded class keeps whatever the annotation said, type
            // arguments included, and the method table is keyed by the bare name.
            // The class that declares it may be a supertype.
            let owner = base_type(&owner);
            let supers = self.classes.get(&owner).map(|m| m.supers.as_slice());
            std::iter::once(&owner)
                .chain(supers.unwrap_or_default())
                .find_map(|o| self.member_arity.get(&method_sub_name(o, name)).copied())?
        };
        if arity == 0 {
            return None;
        }
        self.obj_counter += 1;
        // A leading space, as every other synthetic binding here does: no source
        // name can collide with it.
        let held = format!(" etarecv_{}", self.obj_counter);
        let params: Vec<String> = (0..arity).map(|i| format!("$eta{i}")).collect();
        let lambda = Expr::Lambda {
            params: params.clone(),
            body: Box::new(Expr::Method {
                recv: Box::new(Expr::Var(held.clone())),
                name: name.to_string(),
                args: params.into_iter().map(Expr::Var).collect(),
                line: 0,
            }),
            partial: false,
        };
        Some(Expr::Block(vec![
            Stmt {
                line: 0,
                kind: StmtKind::Local {
                    is_val: true,
                    is_lazy: false,
                    ty: None,
                    name: held,
                    init: Some(recv.clone()),
                },
            },
            Stmt {
                line: 0,
                kind: StmtKind::Expr(lambda),
            },
        ]))
    }

    /// Fold a trailing argument clause back into the call it continues.
    ///
    /// `def use(n: Int)(f: Int => Int)` declares ONE function of two parameters
    /// — [`crate::parser::Parser::param_list`] flattens the clauses — but the
    /// call `use(3)(g)` parses as an `apply` on `use(3)`, and `use(3)` alone is
    /// an under-applied `def`, so the `apply` would land on whatever the first
    /// clause returned (`value 3 cannot be applied to arguments`).
    ///
    /// Rejoin the clauses when the callee is a `def` whose declared arity is
    /// exactly what the two clauses together supply. That is the only reading
    /// which can be right, and it deliberately does NOT fire when the arity is
    /// already satisfied: `def mk(n: Int): Int => Int`, called `mk(1)(2)`, is a
    /// complete call whose RESULT is applied, and must keep dispatching through
    /// `apply`. A name that is not a `def` at all (a `val` holding a function,
    /// a collection being indexed) never matches either.
    /// [`Compiler::uncurry`] for a chain of clauses that leaves parameters to
    /// their DEFAULTS: `def f(a: Int, b: Int = 0)(c: Int = a + b)` called
    /// `f(1)(5)` or `f(1, 2)()`. The arities no longer add up, so each clause
    /// is placed at its own declared start — a later clause's arguments become
    /// NAMED arguments for that clause's parameters, which is exactly where
    /// Scala puts them — and the defaults fill the rest.
    ///
    /// Only a chain that writes EVERY explicit clause merges, since that is a
    /// complete application in Scala; one clause short is an eta-expansion
    /// (`add(10)`), and one clause over applies the call's result.
    fn uncurry_with_defaults(&self, recv: &Expr, args: &[Expr], line: u32) -> Option<Expr> {
        // The chain's head — a `def` call or a user member call — and the
        // argument clauses written on it, in order.
        fn clauses(e: &Expr) -> Option<(&Expr, Vec<Vec<Expr>>)> {
            match e {
                Expr::Call { args, .. } => Some((e, vec![args.clone()])),
                Expr::Method {
                    recv, name, args, ..
                } if name == "apply" => {
                    let (head, mut all) = clauses(recv)?;
                    all.push(args.clone());
                    Some((head, all))
                }
                Expr::Method { args, .. } => Some((e, vec![args.clone()])),
                _ => None,
            }
        }
        let (head, mut written) = clauses(recv)?;
        written.push(args.to_vec());
        let key = match head {
            Expr::Call { name, .. } if self.func_arity.contains_key(name) => name.clone(),
            Expr::Method {
                recv: r, name: m, ..
            } => self.member_call_key(r, m, false)?,
            Expr::Call { name, .. } => self.sibling_key(name)?,
            _ => return None,
        };
        let (params, sig, captured) = self.func_sig.get(&key)?;
        if sig.iter().any(|p| p.vararg) {
            return None;
        }
        let (params, sig) = (
            &params[..params.len() - captured],
            &sig[..params.len() - captured],
        );
        let first = &mut written[0];
        let captures = first.split_off(first.len().checked_sub(*captured)?);
        let explicit: Vec<usize> = (0..params.len())
            .filter(|&i| (i == 0 || sig[i].clause_start) && !sig[i].implicit_clause)
            .collect();
        if written.len() != explicit.len() {
            return None;
        }
        let mut merged = Vec::new();
        for (k, clause) in written.iter().enumerate() {
            let start = explicit[k];
            let end = (start + 1..params.len())
                .find(|&i| sig[i].clause_start)
                .unwrap_or(params.len());
            // The first clause may name its own arguments; `adapt_args` places
            // them. A later clause's are renamed below, so it must be positional.
            let named = clause.iter().any(|a| matches!(a, Expr::NamedArg { .. }));
            if clause.len() > end - start
                || (k > 0 && named)
                || (!named
                    && sig[start + clause.len()..end]
                        .iter()
                        .any(|p| p.default.is_none()))
            {
                return None;
            }
            for (j, a) in clause.iter().enumerate() {
                merged.push(if k == 0 {
                    a.clone()
                } else {
                    Expr::NamedArg {
                        name: params[start + j].clone(),
                        value: Box::new(a.clone()),
                    }
                });
            }
        }
        merged.extend(captures);
        Some(match head {
            Expr::Method {
                recv: r, name: m, ..
            } => Expr::Method {
                recv: r.clone(),
                name: m.clone(),
                args: merged,
                line,
            },
            Expr::Call { name, .. } => Expr::Call {
                name: name.clone(),
                args: merged,
                line,
            },
            _ => return None,
        })
    }

    /// The `Owner$m` signature key a bare `m(…)` names inside the class or
    /// object whose member is being compiled.
    fn sibling_key(&self, name: &str) -> Option<String> {
        let owner = match (&self.current_class, &self.current_object) {
            (Some((c, _)), _) => c,
            (None, Some(o)) => o,
            _ => return None,
        };
        let supers = self.classes.get(owner).map(|m| m.supers.as_slice());
        std::iter::once(owner)
            .chain(supers.unwrap_or_default())
            .map(|o| method_sub_name(o, name))
            .find(|k| self.func_sig.contains_key(k))
    }

    fn uncurry(&self, recv: &Expr, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
        if name != "apply" {
            return None;
        }
        // `f(a)(b)(c)` is `apply` on `apply` on the call `f(a)`: fold the whole
        // chain, so every clause of a three-clause `def` reaches its parameters.
        fn base_call(e: &Expr) -> Option<(&String, usize, Vec<Expr>)> {
            match e {
                Expr::Call { name, args, .. } => Some((name, args.len(), args.clone())),
                Expr::Method {
                    recv, name, args, ..
                } if name == "apply" => {
                    let (callee, first, mut all) = base_call(recv)?;
                    all.extend(args.iter().cloned());
                    Some((callee, first, all))
                }
                _ => None,
            }
        }
        let Some((callee, head, first)) = base_call(recv) else {
            return self.uncurry_with_defaults(recv, args, line);
        };
        let Some(&arity) = self.func_arity.get(callee) else {
            return self.uncurry_with_defaults(recv, args, line);
        };
        if first.len() >= arity || first.len() + args.len() != arity {
            return self.uncurry_with_defaults(recv, args, line);
        }
        let mut all = first;
        all.extend_from_slice(args);
        // A lifted `def`'s captures were appended to the first clause; they
        // follow the last.
        let captured = self.func_sig.get(callee).map_or(0, |(_, _, c)| *c);
        all[head.checked_sub(captured)?..].rotate_left(captured);
        Some(Expr::Call {
            name: callee.clone(),
            args: all,
            line,
        })
    }

    /// The widths a lambda passed to `recv.name(…)` binds its parameters to.
    ///
    /// Every traversal here hands the lambda ELEMENTS of the receiver, so one
    /// element width types every parameter: `map`/`filter`/`forall` take one,
    /// and `reduce` takes two of the same type. The folds type their
    /// ACCUMULATOR by the seed (`foldLeft[B](z: B)(op: (B, A) => B)`, and
    /// `foldRight`'s second parameter), so `xs.foldLeft(0)(_ + _)` over `Int`s
    /// wraps at 32 bits; `fold[A1 >: A]` only when seed and elements agree,
    /// since any other pair is a type Scala's `+` rejects. Absent are the
    /// `zip`ped traversals, whose parameter is a pair.
    fn traversal_param_widths(&self, recv: &Expr, name: &str, args: &[Expr]) -> Vec<NumTy> {
        if let ("foldLeft" | "foldRight" | "fold", [seed, _]) = (name, args) {
            let (acc, elem) = (self.num_ty(seed), self.elem_ty(recv));
            return match name {
                "foldLeft" => vec![acc, elem],
                "foldRight" => vec![elem, acc],
                _ if acc == elem => vec![acc, acc],
                _ => Vec::new(),
            };
        }
        let arity = match name {
            _ if ELEMENT_TRAVERSALS.contains(&name) => 1,
            "reduce" | "reduceLeft" | "reduceRight" | "reduceOption" => 2,
            _ => return Vec::new(),
        };
        let elem = self.elem_ty(recv);
        if elem == NumTy::Unknown {
            return Vec::new();
        }
        vec![elem; arity]
    }

    /// Lower postfix `recv.name(args)`. Dispatch order:
    ///
    /// 1. **Static object member** — `Obj.method(...)` calls `Obj$method`;
    ///    `Obj.val` reads the `Obj.val` global.
    /// 2. **Instance method** — when some class declares `def name`, emit a
    ///    runtime class-tag dispatch chain (with a [`SMETHOD`] fallback).
    /// 3. **Fallback** — the universal `SMETHOD` builtin (String/Int/Double
    ///    stdlib and host-heap field/`toString`/`hashCode`/`equals` access).
    fn method_inner(
        &mut self,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<(), String> {
        // A shift is evaluated at the RECEIVER's width: `1 << 40` masks the
        // distance to five bits and answers 256, while `1L << 40` masks to six
        // and answers 1099511627776. The host cannot tell the two apart from the
        // value alone, so a `Long` receiver is dispatched under a distinct name.
        // The radix renderings are the same problem without an argument: they
        // print the two's-complement BIT PATTERN, so `(-1).toHexString` is eight
        // digits and `(-1L).toHexString` is sixteen. Both receivers are one
        // `i64` at run time, so the width has to travel in the name.
        let long_recv = self.num_ty(recv) == NumTy::Long;
        let widthed = (args.len() == 1 && matches!(name, "<<" | ">>" | ">>>"))
            || (args.is_empty()
                && matches!(name, "toHexString" | "toBinaryString" | "toOctalString"));
        if widthed && long_recv {
            self.expr(recv)?;
            for a in args {
                self.expr(a)?;
            }
            let nc = self.b.add_constant(Value::str(format!("{name}#long")));
            self.b.emit(Op::LoadConst(nc), line);
            self.b.emit(
                Op::CallBuiltin(crate::host::SMETHOD, args.len() as u8 + 2),
                line,
            );
            return Ok(());
        }
        // `Ordering.Int` / `Ordering.String` / … — the companion's members are
        // namespace, not receiver dispatch. Every one names the natural order;
        // the element type they differ by is a typing concern the runtime does
        // not have (see `host::MAKE_ORDERING`). `.reverse` is then an ordinary
        // method on the value this builds.
        if args.is_empty()
            && matches!(recv, Expr::Var(o) if o == "Ordering")
            && ORDERING_MEMBERS.contains(&name)
        {
            self.b
                .emit(Op::CallBuiltin(crate::host::MAKE_ORDERING, 0), line);
            return Ok(());
        }
        // `Int.MaxValue` and friends — the numeric companion objects' bounds.
        // These are constants, not receiver dispatch, so they fold to a literal.
        if args.is_empty() {
            if let Expr::Var(owner) = recv {
                if let Some(v) = companion_bound(owner, name) {
                    self.b.emit(Op::LoadInt(v), line);
                    return Ok(());
                }
            }
        }
        // `List.empty` / `List.fill(n)(v)` / `Vector.tabulate(n)(f)` / … — a
        // collection COMPANION's factory members, which are a namespace and not
        // receiver dispatch (the companion is not a value here, so reaching this
        // as an ordinary method call reported `empty is not a member of Null`).
        // Each desugars to the equivalent combinator expression and is compiled
        // as if it had been written that way.
        if let Expr::Var(owner) = recv {
            let user_defined = self.objects.contains_key(owner);
            if let Some(desugared) = (!user_defined)
                .then(|| companion_factory(owner, name, args, line))
                .flatten()
            {
                return self.expr(&desugared);
            }
        }
        // `Range.Long(a, b, s)` / `Range.BigInt.inclusive(a, b, s)` — the
        // `NumericRange` factories, which are `a until b by s` (or `to`) over
        // the element type.
        if let Some(e) = numeric_range_factory(recv, name, args, line) {
            return self.expr(&e);
        }
        // A `case class` companion's `unapply`, called explicitly. Scala 3
        // derives it as a name-based extractor that answers the instance
        // ITSELF — the pattern matcher then reads `_1`/`_2` off it — so
        // `P.unapply(P(1, "q"))` is `P(1,q)` and not `Some((1, "q"))`. Pattern
        // position never reaches here: `case P(a, b) =>` lowers to the field
        // reads directly.
        if name == "unapply" && args.len() == 1 {
            if let Expr::Var(owner) = recv {
                if self.classes.get(owner).is_some_and(|m| m.is_case) {
                    return self.expr(&args[0]);
                }
            }
        }
        // `P.apply(a, b)` on a `case class` is the synthesized factory, exactly
        // `P(a, b)`, unless the companion declares its own `apply`.
        if name == "apply" {
            if let Expr::Var(owner) = recv {
                let own_apply = self
                    .objects
                    .get(owner)
                    .is_some_and(|m| m.methods.contains("apply"));
                if !own_apply && self.classes.get(owner).is_some_and(|m| m.is_case) {
                    // An unapplied `P.apply` is the factory as a function value.
                    if args.is_empty() && self.classes[owner].arity > 0 {
                        return self.case_factory_value(owner);
                    }
                    return self.call(owner, args, line);
                }
            }
        }
        // `super.m(args)` — skip this class in the linearization and call the
        // nearest supertype that defines `m` (a static call, as the JVM's
        // `invokespecial` is).
        if let Expr::Var(v) = recv {
            if v == "super" {
                return self.super_call(name, args, line, None);
            }
            if let Some(q) = v.strip_prefix("super[").and_then(|q| q.strip_suffix(']')) {
                return self.super_call(name, args, line, Some(q));
            }
        }
        // `x.isInstanceOf[T]` is the runtime type test the parser captured the
        // type name for; `x.asInstanceOf[T]` is a static assertion with no
        // runtime effect on a dynamically typed value model (see `BUGS.md`).
        match (name, args) {
            ("isInstanceOf", [ty @ Expr::Str(_)]) => {
                self.expr(recv)?;
                self.expr(ty)?;
                self.b.emit(Op::CallBuiltin(crate::host::SISTYPE, 2), line);
                return Ok(());
            }
            ("asInstanceOf", [ty @ Expr::Str(_)]) => {
                self.expr(recv)?;
                self.expr(ty)?;
                self.b
                    .emit(Op::CallBuiltin(crate::host::AS_INSTANCE, 2), line);
                return Ok(());
            }
            _ => {}
        }
        if let Expr::Var(obj) = recv {
            let member = self
                .objects
                .get(obj)
                .map(|m| (m.methods.contains(name), m.vals.contains(name)));
            if let Some((is_method, is_val)) = member {
                if is_method {
                    let owner = self.object_method_owner(obj, name);
                    if self.applies_paramless_result(&owner, name, args) {
                        let call = Expr::Method {
                            recv: Box::new(recv.clone()),
                            name: name.to_string(),
                            args: Vec::new(),
                            line,
                        };
                        return self.method(&call, "apply", args, line);
                    }
                    self.emit_object_guard(obj);
                    for a in args {
                        self.expr(a)?;
                    }
                    let sub = self.sub_name(&owner, name, args.len())?;
                    let nidx = self.b.add_name(&sub);
                    self.b.emit(Op::Call(nidx, args.len() as u8), line);
                    return Ok(());
                }
                if is_val && args.is_empty() {
                    self.emit_object_guard(obj);
                    let g = self.b.add_name(&object_field_global(obj, name));
                    self.b.emit(Op::GetVar(g), line);
                    return Ok(());
                }
            }
        }
        let classes = self.method_index.get(name).cloned();
        if let Some(classes) = classes.filter(|_| !self.is_library_module(recv)) {
            return self.dispatch_instance_method(recv, name, args, &classes, line);
        }
        // A SAM trait's method that no class implements: every receiver is a
        // converted function literal.
        if self.sam_methods.contains(name) {
            let tagged = self.dispatch_name(name);
            return self.emit_smethod(recv, &tagged, args, line);
        }
        // `mutable.ListBuffer(…)` / `scala.collection.mutable.Set(…)` — a
        // package member, not a receiver method, so it lowers to the collection
        // literal its name selects.
        if mutable_module(recv) {
            if let Some(ctor) = mutable_ctor(name) {
                let harmonized = self.harmonized_elements(args);
                return self.collection(ctor, harmonized.as_deref().unwrap_or(args));
            }
        }
        // `mutable.ArrayBuffer.empty[Int]` — the factory's empty instance.
        if let (
            Expr::Method {
                recv: pkg,
                name: kind,
                args: none,
                ..
            },
            "empty",
            [],
        ) = (recv, name, args)
        {
            if none.is_empty() && mutable_module(pkg) {
                if let Some(ctor) = mutable_ctor(kind) {
                    return self.collection(ctor, &[]);
                }
            }
        }
        // `ArrayBuffer.empty[Int]` / `Queue.from(xs)` through a selector import
        // of the mutable collection, and `mutable.Queue.from(xs)` through the
        // package: the factory's `empty` and `from`.
        let factory_kind = match recv {
            Expr::Var(k) if self.is_library_name(k) => Some(k.as_str()),
            Expr::Method {
                recv: pkg,
                name: k,
                args: none,
                ..
            } if none.is_empty() && mutable_module(pkg) => Some(k.as_str()),
            _ => None,
        };
        // The package spelling also covers `Set`/`Map`, which a bare name does
        // not (it is the immutable one there).
        let ctor = match recv {
            Expr::Var(_) => factory_kind.and_then(bare_mutable_ctor),
            _ => factory_kind.and_then(mutable_ctor),
        };
        if let Some(ctor) = ctor {
            match (name, args) {
                ("empty", []) => return self.collection(ctor, &[]),
                ("from", [xs]) => {
                    let spread = Expr::Collection {
                        targs: Vec::new(),
                        ctor: crate::parser::SPREAD.to_string(),
                        elems: vec![xs.clone()],
                    };
                    return self.collection(ctor, &[spread]);
                }
                // The one-dimensional element factories — `fill(n)(v)`,
                // `tabulate(n)(f)`, `range`, `iterate`, `unfold` — are the
                // `List` companion's, built into this collection. A keyed or
                // text collection has no such members.
                ("fill" | "tabulate" | "unfold", [_, _])
                | ("range", [_, _] | [_, _, _])
                | ("iterate", [_, _, _])
                    if !matches!(
                        ctor,
                        "mutable.Map"
                            | "LinkedHashMap"
                            | "mutable.TreeMap"
                            | "StringBuilder"
                            | "PriorityQueue"
                    ) =>
                {
                    if let Some(list) = companion_factory("List", name, args, line) {
                        let spread = Expr::Collection {
                            targs: Vec::new(),
                            ctor: crate::parser::SPREAD.to_string(),
                            elems: vec![list],
                        };
                        return self.collection(ctor, &[spread]);
                    }
                }
                _ => {}
            }
        }
        // `String.format(fmt, args…)` — the JDK static, which is a namespace
        // access rather than a receiver method. It is `fmt.format(args…)`, so it
        // lowers to exactly that and shares the one formatter implementation.
        if name == "format" && matches!(recv, Expr::Var(n) if n == "String") && !args.is_empty() {
            let (fmt, rest) = args.split_first().expect("non-empty");
            return self.method(fmt, "format", rest, line);
        }
        // `fmt.format(args…)` where some argument's boxed class is provably
        // `Byte`/`Short`/`Long`: the class is a static fact the runtime value
        // does not carry, so it travels beside the arguments.
        if name == "format"
            && self.static_type_name(recv).as_deref() == Some("String")
            && spread_operand(args).is_none()
            && args.iter().any(|a| self.int_box(a).is_some())
            && !self.classes.values().any(|c| c.responds.contains(name))
            && !self.objects.values().any(|o| o.methods.contains(name))
        {
            let codes: String = args
                .iter()
                .map(|a| self.int_box(a).map_or('?', crate::host::IntBox::code))
                .collect();
            self.expr(recv)?;
            let k = self.b.add_constant(Value::str(codes));
            self.b.emit(Op::LoadConst(k), line);
            for a in args {
                self.expr(a)?;
            }
            let argc = u8::try_from(args.len() + 2)
                .map_err(|_| format!("scalars: too many format arguments on line {line}"))?;
            self.b
                .emit(Op::CallBuiltin(crate::host::FORMAT_TYPED, argc), line);
            return Ok(());
        }
        // `Ordering.Int` / `Ordering.by(f)` / `Ordering[Int].compare(a, b)` —
        // the `scala.math.Ordering` companion. A FACTORY member builds the
        // ordering value; any other member is a method on the natural ordering
        // `Ordering[T]` denotes, so it is emitted as a call on that.
        if is_ordering_module(recv) {
            // A FACTORY is the two function-taking builders plus the type
            // members, which merely name the element type. Anything else is a
            // METHOD on the natural ordering `Ordering[T]` denotes — including
            // the zero-argument `reverse`, which must not be mistaken for a type
            // member: `Ordering[T].reverse` would then build an unreversed
            // natural ordering and `xs.sorted(…)` would silently sort ASCENDING.
            let factory =
                matches!(name, "by" | "on" | "fromLessThan") || ORDERING_MEMBERS.contains(&name);
            let member = if factory { name } else { "Int" };
            if factory {
                for a in args {
                    self.expr(a)?;
                }
            }
            let mc = self.b.add_constant(Value::str(member));
            self.b.emit(Op::LoadConst(mc), line);
            let argc = if factory { args.len() as u8 + 1 } else { 1 };
            self.b
                .emit(Op::CallBuiltin(crate::host::MAKE_ORDERING, argc), line);
            if factory {
                return Ok(());
            }
            for a in args {
                self.expr(a)?;
            }
            let nc = self.b.add_constant(Value::str(name.to_string()));
            self.b.emit(Op::LoadConst(nc), line);
            self.b.emit(
                Op::CallBuiltin(crate::host::SMETHOD, args.len() as u8 + 2),
                line,
            );
            return Ok(());
        }
        // `Int.MaxValue` / `Integer.parseInt(…)` / `Character.isDigit(c)` /
        // `String.valueOf(x)` — a boxed-primitive or `String` COMPANION, which
        // like `math` is a namespace rather than a receiver. The module name
        // travels with the member so the host can keep `scala.Int`'s members
        // apart from `java.lang.Integer`'s.
        // `scala.util.Sorting.quickSort(a)` / `stableSort(a)` — sort an array in
        // place under its implicit `Ordering` and answer `Unit`. Both orders
        // agree on the result, so both are the stable `sortInPlace`.
        if matches!(recv, Expr::Var(m) if m == "Sorting")
            && !self.objects.contains_key("Sorting")
            && !self.vals.contains_key("Sorting")
            && matches!(name, "quickSort" | "stableSort")
            && args.len() == 1
        {
            let sort = Expr::Method {
                recv: Box::new(args[0].clone()),
                name: "sortInPlace".to_string(),
                args: Vec::new(),
                line,
            };
            self.expr(&sort)?;
            self.b.emit(Op::Pop, line);
            return self.expr(&Expr::Tuple(Vec::new()));
        }
        if let Some(module) = boxed_module(recv) {
            for a in args {
                self.expr(a)?;
            }
            let nc = self.b.add_constant(Value::str(format!("{module}.{name}")));
            self.b.emit(Op::LoadConst(nc), line);
            self.b.emit(
                Op::CallBuiltin(crate::host::BOXED, args.len() as u8 + 1),
                line,
            );
            return Ok(());
        }
        // `scala.math.<member>` / `math.<member>` / `Math.<member>` — the JDK
        // math module, which is a value namespace rather than a receiver.
        if let Some(java) = math_module(recv) {
            // A math METHOD named without arguments is a function value —
            // `xs.map(math.sqrt)`, `xs.reduce(math.max)` — which Scala
            // eta-expands into a lambda over the method's parameters.
            if args.is_empty() {
                if let Some(arity) = math_method_arity(name) {
                    let params: Vec<String> = (0..arity).map(|i| format!("$ph{i}")).collect();
                    let eta = Expr::Lambda {
                        body: Box::new(Expr::Method {
                            recv: Box::new(recv.clone()),
                            name: name.to_string(),
                            args: params.iter().cloned().map(Expr::Var).collect(),
                            line,
                        }),
                        params,
                        partial: false,
                    };
                    return self.expr(&eta);
                }
            }
            for a in args {
                self.expr(a)?;
            }
            // `java.lang.Math` and `scala.math` are not the same namespace:
            // `Math.signum(5)` widens to `1.0` (the JDK has no `int` overload)
            // where `math.signum(5)` is `1`. The spelling travels with the name.
            let mut member = if java {
                format!("java.{name}")
            } else {
                name.to_string()
            };
            // The `*Exact` family overflows at the width of its overload: an
            // `Int` pair at 32 bits, anything with a `Long` in it at 64. The
            // values carry no width, so the static one travels with the name.
            if name.ends_with("Exact")
                && combine_all(args.iter().map(|a| self.num_ty(a))) == NumTy::Long
            {
                member.push_str(".long");
            }
            let nc = self.b.add_constant(Value::str(member));
            self.b.emit(Op::LoadConst(nc), line);
            self.b.emit(
                Op::CallBuiltin(crate::host::SMATH, args.len() as u8 + 1),
                line,
            );
            return Ok(());
        }
        // `a to b` / `a until b` — build a first-class `Range`. A `by` step then
        // rebuilds it through the host (see `crate::host`), so `(1 to 9 by 2)`
        // is one range value rather than a chain of collections.
        // `xs.to(Vector)` — a conversion named by the target's companion, the
        // same one `xs.toVector` makes; not a range.
        if let ("to", [factory]) = (name, args) {
            if is_collection_companion(factory) {
                return self.method(factory, "from", std::slice::from_ref(recv), line);
            }
        }
        if let ("to", [Expr::Var(target)]) = (name, args) {
            if !self.classes.contains_key(target) && !self.objects.contains_key(target) {
                if let Some(conv) = factory_conversion(target) {
                    return self.emit_smethod(recv, conv, &[], line);
                }
            }
        }
        // `a.to(b, step)` / `a.until(b, step)` — the method spelling of `by`.
        if (name == "to" || name == "until") && args.len() == 2 {
            let range = Expr::Method {
                recv: Box::new(recv.clone()),
                name: name.to_string(),
                args: vec![args[0].clone()],
                line,
            };
            return self.expr(&Expr::Method {
                recv: Box::new(range),
                name: "by".to_string(),
                args: vec![args[1].clone()],
                line,
            });
        }
        if (name == "to" || name == "until") && args.len() == 1 {
            self.expr(recv)?;
            self.expr(&args[0])?;
            self.b.emit(
                if name == "to" {
                    Op::LoadTrue
                } else {
                    Op::LoadFalse
                },
                line,
            );
            self.b.emit(Op::LoadInt(1), line);
            // A `Long` receiver builds a `NumericRange[Long]`, which prints as
            // one; the values alone cannot say so.
            if self.num_ty(recv) == NumTy::Long {
                self.b.emit(Op::LoadTrue, line);
                self.b
                    .emit(Op::CallBuiltin(crate::host::MAKE_RANGE, 5), line);
            } else {
                self.b
                    .emit(Op::CallBuiltin(crate::host::MAKE_RANGE, 4), line);
            }
            return Ok(());
        }
        self.emit_smethod(recv, name, args, line)
    }

    /// Emit the universal [`SMETHOD`] dispatch: receiver (deepest), args, then the
    /// method-name string.
    fn emit_smethod(
        &mut self,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
    ) -> Result<(), String> {
        self.emit_method_builtin(recv, name, args, line, crate::host::SMETHOD)
    }

    /// [`Compiler::emit_smethod`] through the builtin `id`, which shares
    /// `SMETHOD`'s stack layout (`MEMBER_SOFT`).
    fn emit_method_builtin(
        &mut self,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        line: u32,
        id: u16,
    ) -> Result<(), String> {
        self.expr(recv)?;
        let by_name = library_by_name_arg(name, args.len());
        for (i, a) in args.iter().enumerate() {
            if by_name == Some(i) && !self.method_index.contains_key(name) {
                self.lambda(&[], a, false)?;
                self.b.emit(Op::CallBuiltin(crate::host::BYNAME, 1), line);
            } else {
                self.expr(a)?;
            }
        }
        let nc = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(nc), line);
        self.b.emit(Op::CallBuiltin(id, args.len() as u8 + 2), line);
        Ok(())
    }

    /// Emit a runtime class-tag dispatch chain for `recv.name(args)`: evaluate the
    /// receiver once, read its class, and for each class defining `name` compare
    /// the tag and call `Class$name` with `this` + args. A receiver whose class
    /// matches none falls back to [`SMETHOD`] (non-object receivers, field reads).
    /// The member name the universal dispatcher is handed for `name`: tagged
    /// with [`crate::host::SAM_PREFIX`] when `name` is a SAM trait's abstract
    /// method, so a function value reaching it is applied.
    fn dispatch_name(&self, name: &str) -> String {
        if self.sam_methods.contains(name) {
            format!("{}{name}", crate::host::SAM_PREFIX)
        } else {
            name.to_string()
        }
    }

    fn dispatch_instance_method(
        &mut self,
        recv: &Expr,
        name: &str,
        args: &[Expr],
        classes: &[(String, String)],
        line: u32,
    ) -> Result<(), String> {
        // Every candidate a parameterless `def`: the arguments apply its result.
        if !classes.is_empty()
            && classes
                .iter()
                .all(|(_, owner)| self.applies_paramless_result(owner, name, args))
        {
            let call = Expr::Method {
                recv: Box::new(recv.clone()),
                name: name.to_string(),
                args: Vec::new(),
                line,
            };
            return self.method(&call, "apply", args, line);
        }
        // A single implementation and a receiver already known to be that class
        // needs no tag test: call it directly.
        if let [(tag, owner)] = classes {
            if matches!(recv, Expr::Var(v) if v == "this")
                && self.current_class.as_ref().is_some_and(|(c, _)| c == tag)
            {
                self.expr(recv)?;
                for a in args {
                    self.expr(a)?;
                }
                let sub = self.sub_name(owner, name, args.len())?;
                let nidx = self.b.add_name(&sub);
                self.b.emit(Op::Call(nidx, args.len() as u8 + 1), line);
                return Ok(());
            }
        }
        self.expr(recv)?;
        self.obj_counter += 1;
        let n = self.obj_counter;
        let t = self.declare_place(&format!(" recv_{n}"));
        self.emit_store(t);
        self.emit_load(t);
        self.b
            .emit(Op::CallBuiltin(crate::host::OBJ_CLASS, 1), line);
        let cls = self.declare_place(&format!(" cls_{n}"));
        self.emit_store(cls);

        let mut end_jumps = Vec::new();
        for (tag, owner) in classes {
            self.emit_load(cls);
            let cc = self.b.add_constant(Value::str(tag.clone()));
            self.b.emit(Op::LoadConst(cc), line);
            self.b.emit(Op::NumEq, line);
            let jf = self.b.emit(Op::JumpIfFalse(0), line);
            self.emit_load(t);
            if name == "map" && matches!(args, [f] if is_for_identity(f)) {
                end_jumps.push(self.b.emit(Op::Jump(0), line));
                let next = self.b.current_pos();
                self.b.patch_jump(jf, next);
                continue;
            }
            // The clause this class's method leaves to the compiler, when the
            // receiver's type was not known to supply it before dispatch.
            let filled = self.fill_member_args(owner, name, args, line);
            let args = filled.as_deref().unwrap_or(args);
            for a in args {
                self.expr(a)?;
            }
            let sub = self.sub_name(owner, name, args.len())?;
            let nidx = self.b.add_name(&sub);
            self.b.emit(Op::Call(nidx, args.len() as u8 + 1), line);
            end_jumps.push(self.b.emit(Op::Jump(0), line));
            let next = self.b.current_pos();
            self.b.patch_jump(jf, next);
        }
        // Fallback: universal dispatcher on the stored receiver.
        self.emit_load(t);
        let spread = Self::bulk_spread(name, args);
        let (name, args) = match &spread {
            Some((bulk, args)) => (*bulk, args.as_slice()),
            None => (name, args),
        };
        for a in args {
            match spread_operand(std::slice::from_ref(a)) {
                Some(seq) => self.expr(&seq)?,
                None => self.expr(a)?,
            }
        }
        let nc = self.b.add_constant(Value::str(self.dispatch_name(name)));
        self.b.emit(Op::LoadConst(nc), line);
        self.b.emit(
            Op::CallBuiltin(crate::host::SMETHOD, args.len() as u8 + 2),
            line,
        );
        let end = self.b.current_pos();
        for je in end_jumps {
            self.b.patch_jump(je, end);
        }
        Ok(())
    }

    /// `2.0 * v` where `v` is an instance of the program's class, which no
    /// `Double.*` accepts: the operator is found on an enrichment of the left
    /// operand — an extension taking that class — or on what an implicit
    /// conversion makes of it.
    fn enriched_operand(&self, op: BinOp, lhs: &Expr, rhs: &Expr) -> Option<Expr> {
        let sym = user_operator_name(op);
        if sym.is_empty() || self.extensions.is_empty() && self.conversions.is_empty() {
            return None;
        }
        let class = self.class_of(rhs)?;
        let from = self.static_type_name(lhs)?;
        if self.classes.contains_key(&base_type(&from)) {
            return None;
        }
        let widens = |to: &str| to == "Double" && matches!(from.as_str(), "Int" | "Long" | "Float");
        let takes_class = |f: &str| {
            let second = self.func_sig.get(f).and_then(|(_, sig, _)| sig.get(1));
            second.and_then(|p| p.ty.as_deref()).map(base_type) == Some(class.clone())
        };
        let extension = self.extensions.iter().find(|(recv, name, f)| {
            let recv = base_type(recv);
            name == sym && (recv == from || widens(&recv)) && takes_class(f)
        });
        if let Some((_, _, f)) = extension {
            return Some(Expr::Call {
                name: f.clone(),
                args: vec![lhs.clone(), rhs.clone()],
                line: 0,
            });
        }
        let to = &self.conversions.iter().find(|c| {
            base_type(&c.from) == from && self.class_defines_method(&base_type(&c.to), sym)
        })?;
        Some(Expr::Method {
            recv: Box::new(self.converted(lhs, Some(&to.to))?),
            name: sym.to_string(),
            args: vec![rhs.clone()],
            line: 0,
        })
    }

    /// `a && b`, `a || b` or `a :: b` where a class of the program declares the
    /// operator: the receiver (`b` for `::`) is evaluated once and its class
    /// decides, at run time, between that method and the standard meaning.
    fn user_short_circuit(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr) -> Result<bool, String> {
        let sym = match op {
            BinOp::And => "&&",
            BinOp::Or => "||",
            BinOp::Cons => "::",
            _ => return Ok(false),
        };
        let done = |e: &Expr| matches!(e, Expr::Var(n) if n.starts_with(" uop_"));
        let Some(classes) = self.method_index.get(sym).cloned() else {
            return Ok(false);
        };
        if done(lhs) || done(rhs) {
            return Ok(false);
        }
        self.obj_counter += 1;
        let bind = |c: &mut Self, side: &str, e: &Expr| -> Result<Expr, String> {
            let name = format!(" uop_{side}{}", c.obj_counter);
            c.expr(e)?;
            let place = c.declare_place(&name);
            c.emit_store(place);
            Ok(Expr::Var(name))
        };
        let first = bind(self, "l", lhs)?;
        let (recv, arg) = if op == BinOp::Cons {
            (bind(self, "r", rhs)?, first.clone())
        } else {
            (first.clone(), rhs.clone())
        };
        let mut end_jumps = Vec::new();
        for (tag, owner) in &classes {
            self.expr(&recv)?;
            self.b.emit(Op::CallBuiltin(crate::host::OBJ_CLASS, 1), 0);
            let tag = self.b.add_constant(Value::str(tag.clone()));
            self.b.emit(Op::LoadConst(tag), 0);
            self.b.emit(Op::NumEq, 0);
            let next = self.b.emit(Op::JumpIfFalse(0), 0);
            self.expr(&recv)?;
            let arg = std::slice::from_ref(&arg);
            let filled = self.fill_member_args(owner, sym, arg, 0);
            for a in filled.as_deref().unwrap_or(arg) {
                self.expr(a)?;
            }
            let sub = self.sub_name(owner, sym, 1)?;
            let sub = self.b.add_name(&sub);
            self.b.emit(Op::Call(sub, 2), 0);
            end_jumps.push(self.b.emit(Op::Jump(0), 0));
            self.b.patch_jump(next, self.b.current_pos());
        }
        if op == BinOp::Cons {
            self.binary(op, &first, &recv)?;
        } else {
            self.binary(op, &first, rhs)?;
        }
        let end = self.b.current_pos();
        for jump in end_jumps {
            self.b.patch_jump(jump, end);
        }
        Ok(true)
    }

    /// `a + b` where `a` may be an instance of a class that declares the
    /// operator itself (`case class V(x: Int) { def +(o: V) = … }`).
    ///
    /// The infix spelling lowers to a native arithmetic op whose non-numeric
    /// fallback cannot re-enter the VM to run a user method, so — as with
    /// [`Self::ordered_relational`] — the choice is made here: both operands go
    /// into temporaries (each evaluated once), and a runtime class-tag chain
    /// calls `Class$+` for every class defining the operator. Any other receiver
    /// falls through to the ordinary lowering of the same two temporaries.
    ///
    /// Emits nothing (answers `false`) when no class defines the operator, or
    /// when the left operand is statically a number or a `String` — those keep
    /// exactly the bytecode, and the `Int`/`Long` width analysis, they had.
    fn user_operator(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr) -> Result<bool, String> {
        let sym = user_operator_name(op);
        if sym.is_empty() {
            return Ok(false);
        }
        // The fallback below re-enters `binary` on the two temporaries; their
        // `" uop_"` names (a space no source identifier can start with) stop
        // the recursion there.
        if matches!(lhs, Expr::Var(n) if n.starts_with(" uop_"))
            || self.num_ty(lhs) != NumTy::Unknown
            || yields_strings(lhs)
        {
            return Ok(false);
        }
        let Some(classes) = self.method_index.get(sym).cloned() else {
            return Ok(false);
        };
        self.obj_counter += 1;
        let n = self.obj_counter;
        let (tn, un) = (format!(" uop_l{n}"), format!(" uop_r{n}"));
        self.expr(lhs)?;
        let t = self.declare_place(&tn);
        self.emit_store(t);
        // An operand of another type reaches the operator's declared parameter
        // through an implicit conversion, as any argument does.
        let param = self.class_of(lhs).and_then(|class| {
            let owner = self.method_owner(&class, sym)?;
            let (_, sig, _) = self.func_sig.get(&method_sub_name(&owner, sym))?;
            sig.first()?.ty.clone()
        });
        let converted = self.converted(rhs, param.as_deref());
        self.expr(converted.as_ref().unwrap_or(rhs))?;
        let u = self.declare_place(&un);
        self.emit_store(u);
        self.emit_load(t);
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_CLASS, 1), 0);
        let cls = self.declare_place(&format!(" uop_c{n}"));
        self.emit_store(cls);

        let mut end_jumps = Vec::new();
        for (tag, owner) in &classes {
            self.emit_load(cls);
            let cc = self.b.add_constant(Value::str(tag.clone()));
            self.b.emit(Op::LoadConst(cc), 0);
            self.b.emit(Op::NumEq, 0);
            let jf = self.b.emit(Op::JumpIfFalse(0), 0);
            self.emit_load(t);
            self.emit_load(u);
            let sub = self.sub_name(owner, sym, 1)?;
            let nidx = self.b.add_name(&sub);
            self.b.emit(Op::Call(nidx, 2), 0);
            end_jumps.push(self.b.emit(Op::Jump(0), 0));
            let next = self.b.current_pos();
            self.b.patch_jump(jf, next);
        }
        self.binary(op, &Expr::Var(tn), &Expr::Var(un))?;
        let end = self.b.current_pos();
        for je in end_jumps {
            self.b.patch_jump(je, end);
        }
        Ok(true)
    }

    /// `-p` / `!p` / `~p` where `p` may be an instance of a class declaring
    /// `unary_-` / `unary_!` / `unary_~`. Same shape as [`Self::user_operator`]:
    /// the operand goes into a temporary, a class-tag chain calls the user
    /// method, and any other receiver falls through to the built-in operator.
    /// Answers `false` (emitting nothing) for a statically numeric operand or a
    /// program declaring no such method.
    fn user_unary(&mut self, op: UnOp, rhs: &Expr) -> Result<bool, String> {
        let sym = match op {
            UnOp::Neg => "unary_-",
            UnOp::Not => "unary_!",
            UnOp::Complement => "unary_~",
        };
        if matches!(rhs, Expr::Var(n) if n.starts_with(" uun_"))
            || self.num_ty(rhs) != NumTy::Unknown
        {
            return Ok(false);
        }
        let Some(classes) = self.method_index.get(sym).cloned() else {
            return Ok(false);
        };
        self.obj_counter += 1;
        let tn = format!(" uun_{}", self.obj_counter);
        self.expr(rhs)?;
        let t = self.declare_place(&tn);
        self.emit_store(t);
        self.emit_load(t);
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_CLASS, 1), 0);
        let cls = self.declare_place(&format!("{tn}c"));
        self.emit_store(cls);
        let mut end_jumps = Vec::new();
        for (tag, owner) in &classes {
            self.emit_load(cls);
            let cc = self.b.add_constant(Value::str(tag.clone()));
            self.b.emit(Op::LoadConst(cc), 0);
            self.b.emit(Op::NumEq, 0);
            let jf = self.b.emit(Op::JumpIfFalse(0), 0);
            self.emit_load(t);
            let sub = self.sub_name(owner, sym, 0)?;
            let nidx = self.b.add_name(&sub);
            self.b.emit(Op::Call(nidx, 1), 0);
            end_jumps.push(self.b.emit(Op::Jump(0), 0));
            let next = self.b.current_pos();
            self.b.patch_jump(jf, next);
        }
        self.expr(&Expr::Unary {
            op,
            rhs: Box::new(Expr::Var(tn)),
        })?;
        let end = self.b.current_pos();
        for je in end_jumps {
            self.b.patch_jump(je, end);
        }
        Ok(true)
    }

    /// `a < b` where `a` may be an instance of a class extending `Ordered`.
    ///
    /// Scala's `Ordered` derives `<`/`>`/`<=`/`>=` from the class's own
    /// `compare`, but the infix spelling never becomes a method call in this
    /// frontend: it lowers to `Op::NumLt`, whose non-numeric fallback is
    /// `host::numeric_hook`. That hook cannot run a user `compare` — fusevm
    /// hands it `&self`, with no VM to re-enter — so the choice has to be made
    /// here, at compile time.
    ///
    /// Emits the same runtime class-tag chain as [`Self::dispatch_instance_method`]:
    /// for each class defining `compare`, test the receiver's tag and, on a
    /// match, compare `this.compare(that)` against 0. Any other receiver — an
    /// `Int`, a `String`, a class with no `compare` — falls through to the plain
    /// numeric op, so ordinary comparisons are untouched.
    ///
    /// Answers `false` (emitted nothing) when the program defines no `compare`
    /// at all, which is the overwhelmingly common case: a program without one
    /// gets exactly the bytecode it did before this existed.
    fn ordered_relational(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr) -> Result<bool, String> {
        let Some(classes) = self.method_index.get("compare").cloned() else {
            return Ok(false);
        };
        let vop = match op {
            BinOp::Lt => Op::NumLt,
            BinOp::Gt => Op::NumGt,
            BinOp::Le => Op::NumLe,
            BinOp::Ge => Op::NumGe,
            _ => unreachable!("only the four relational operators route here"),
        };
        // Both operands are evaluated ONCE, into temporaries: the chain reads the
        // receiver twice (for its class tag and for the call) and Scala evaluates
        // each operand exactly once.
        self.obj_counter += 1;
        let n = self.obj_counter;
        self.expr(lhs)?;
        let t = self.declare_place(&format!(" ord_l{n}"));
        self.emit_store(t);
        self.expr(rhs)?;
        let u = self.declare_place(&format!(" ord_r{n}"));
        self.emit_store(u);
        self.emit_load(t);
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_CLASS, 1), 0);
        let cls = self.declare_place(&format!(" ord_c{n}"));
        self.emit_store(cls);

        let mut end_jumps = Vec::new();
        for (tag, owner) in &classes {
            self.emit_load(cls);
            let cc = self.b.add_constant(Value::str(tag.clone()));
            self.b.emit(Op::LoadConst(cc), 0);
            self.b.emit(Op::NumEq, 0);
            let jf = self.b.emit(Op::JumpIfFalse(0), 0);
            self.emit_load(t);
            self.emit_load(u);
            let sub = self.sub_name(owner, "compare", 1)?;
            let nidx = self.b.add_name(&sub);
            self.b.emit(Op::Call(nidx, 2), 0);
            let zero = self.b.add_constant(Value::int(0));
            self.b.emit(Op::LoadConst(zero), 0);
            self.b.emit(vop.clone(), 0);
            end_jumps.push(self.b.emit(Op::Jump(0), 0));
            let next = self.b.current_pos();
            self.b.patch_jump(jf, next);
        }
        self.emit_load(t);
        self.emit_load(u);
        self.b.emit(vop, 0);
        let end = self.b.current_pos();
        for je in end_jumps {
            self.b.patch_jump(je, end);
        }
        Ok(true)
    }

    // ── class / object subroutine emission ──────────────────────────────────

    /// Emit `object`-`val` initialization (before `main`) into the `Name.val`
    /// globals; run any side-effecting body statement for effect.
    /// Give a singleton with `val`s — its own, a supertype's, or the constructor
    /// parameters of the class it passes arguments to (`object O extends C(5)`,
    /// an `enum` case `case Red extends Color(1)`) — a record carrying them, so a read through a VALUE of it
    /// (`List(Red).map(_.rgb)`) finds them as a read through its name does. The
    /// fields are the object's `val`s — the superclass's constructor parameters
    /// first (see [`inherit_into_objects`]) — already initialized into their
    /// `Name.val` globals, so nothing is evaluated twice.
    fn adopt_object_record(&mut self, od: &ObjectDecl) {
        let fields: Vec<&str> = od
            .body
            .iter()
            .filter_map(|s| match &s.kind {
                StmtKind::Local {
                    is_val: true,
                    is_lazy: false,
                    name,
                    ..
                } => Some(name.as_str()),
                _ => None,
            })
            .collect();
        if fields.is_empty() {
            return;
        }
        for f in &fields {
            let g = self.b.add_name(&object_field_global(&od.name, f));
            self.b.emit(Op::GetVar(g), 0);
        }
        let n = self.b.add_constant(Value::str(od.name.clone()));
        let csv = self.b.add_constant(Value::str(fields.join(",")));
        self.b.emit(Op::LoadConst(n), 0);
        self.b.emit(Op::LoadConst(csv), 0);
        self.b.emit(Op::LoadFalse, 0);
        self.b.emit(Op::LoadFalse, 0);
        self.b.emit(
            Op::CallBuiltin(crate::host::OBJ_NEW, fields.len() as u8 + 4),
            0,
        );
        self.b.emit(Op::LoadConst(n), 0);
        self.b.emit(
            if od.is_case {
                Op::LoadTrue
            } else {
                Op::LoadFalse
            },
            0,
        );
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_ADOPT, 3), 0);
        self.b.emit(Op::Pop, 0);
    }

    fn object_inits(&mut self, od: &ObjectDecl) -> Result<(), String> {
        let saved = self.current_object.take();
        self.current_object = Some(od.name.clone());
        for s in &od.body {
            match &s.kind {
                StmtKind::Local { name, init, ty, .. } => {
                    if let Some(e) = init {
                        self.expr(e)?;
                        // `implicit val ord: Ordering[C]` in an object — `C`'s
                        // companion, typically — is `C`'s default ordering.
                        self.emit_ordering_registration(name, ty.as_deref(), s.line);
                        let g = self.b.add_name(&object_field_global(&od.name, name));
                        self.b.emit(Op::SetVar(g), 0);
                    }
                }
                _ => self.stmt(s)?,
            }
        }
        self.current_object = saved;
        Ok(())
    }

    /// Emit a class's `Class$new` constructor subroutine: bind the constructor
    /// params to slots, run the body (evaluating `val`/`var` field initializers
    /// into their slots), then assemble the ordered record via [`OBJ_NEW`].
    fn class_constructor(
        &mut self,
        cd: &ClassDecl,
        by_name: &HashMap<&str, &ClassDecl>,
    ) -> Result<(), String> {
        let nidx = self.b.add_name(&ctor_name(&cd.name));
        let ip = self.b.current_pos();
        self.b.add_sub_entry(nidx, ip);

        let mut slots = HashMap::new();
        let saved_vals = std::mem::take(&mut self.vals);
        let saved_lazies = self.shadow_lazies(
            &cd.params
                .iter()
                .chain(&cd.field_names)
                .cloned()
                .collect::<Vec<_>>(),
        );
        // The class's own fields are in scope by bare name for the whole
        // constructor, so a later field's initializer (`val d = n * 2`) is typed
        // by the parameter it reads.
        let fw = self.class_field_widths(&cd.name);
        let saved_widths = std::mem::replace(&mut self.widths, fw);
        for (i, p) in cd.params.iter().enumerate() {
            slots.insert(p.clone(), i as u16);
            self.vals.insert(p.clone(), true);
        }
        // The constructor body reads a by-name parameter out of its SLOT, which
        // holds the thunk — so it forces exactly where a `def` body does. A
        // `val once = v` field initializer therefore runs the argument once, at
        // construction, and freezes that value, which is what Scala does.
        let saved_ctor_by_name = std::mem::replace(
            &mut self.by_name,
            cd.params
                .iter()
                .zip(&cd.param_by_name)
                .filter(|(_, by)| **by)
                .map(|(p, _)| p.clone())
                .collect(),
        );
        // Its captures arrive after the written arguments; a `var`'s is its cell.
        let mut boxed = boxed_vars(&cd.body, &self.by_name_callees, &self.default_refs);
        for c in &cd.captures {
            slots.insert(c.name.clone(), slots.len() as u16);
            if c.by_ref {
                boxed.insert(c.name.clone());
            } else {
                self.vals.insert(c.name.clone(), true);
            }
        }
        let argc = slots.len();
        self.scope = Some(Scope {
            slots,
            next_slot: argc as u16,
            boxed,
        });
        for i in (0..argc).rev() {
            self.b.emit(Op::SetSlot(i as u16), 0);
        }
        self.emit_f32_param_tys(&cd.param_tys, 0);
        // An exception raised anywhere in construction — an argument, a
        // supertype argument, the body — returns to the `new` site, whose own
        // check carries it on; with no frame here the check was the top-level
        // one, and a `require` failing in a class body inside a `try` stopped
        // the run instead of reaching the handler.
        self.push_unwind(UnwindKind::Def);
        // Supertype initialization, in Scala's order: every `extends P(args)`
        // argument list is evaluated first, walking *up* the superclass chain
        // (each level's arguments are written in terms of the level below it),
        // and only then do the constructor bodies run base-most first, so a
        // class body can read the fields its supertypes just initialized.
        let mut level = cd;
        while let Some(parent) = level.parents.first().and_then(|p| by_name.get(p.as_str())) {
            for ((name, by), arg) in parent
                .params
                .iter()
                .zip(&parent.param_by_name)
                .zip(&level.super_args)
            {
                // A BY-NAME parent parameter takes the argument unevaluated, the
                // same as one written at a `new` — so `class S(x: => Int) extends
                // Q(x * 2, 1)` does not run `x * 2` here, and each read of `a`
                // inside `Q` runs it afresh. Evaluating it at this point ran the
                // subclass's own by-name argument once, at construction.
                if *by {
                    self.expr(&Expr::Lambda {
                        params: Vec::new(),
                        body: Box::new(arg.clone()),
                        partial: false,
                    })?;
                } else {
                    self.expr(arg)?;
                }
                let place = self.declare_place(name);
                self.emit_store(place);
                self.vals.insert(name.clone(), true);
                if *by {
                    self.by_name.insert(name.clone());
                }
            }
            level = parent;
        }
        // The JDK throwable the chain bottoms out in takes the base class's
        // `extends` arguments, evaluated in the scope the loop above just
        // bound, and its `(message, cause)` becomes the hidden field.
        if let Some(base) = throwable_base(cd, by_name) {
            for a in &base.super_args {
                self.expr(a)?;
            }
            self.b.emit(
                Op::CallBuiltin(crate::host::THROWABLE_STATE, base.super_args.len() as u8),
                0,
            );
            let place = self.declare_place(crate::host::THROWABLE_FIELD);
            self.emit_store(place);
        }
        let supers: Vec<String> = self.classes[&cd.name].supers.clone();
        for anc in supers.iter().rev() {
            let Some(p) = by_name.get(anc.as_str()) else {
                continue;
            };
            for s in &p.body {
                self.stmt(s)?;
            }
        }
        for s in &cd.body {
            self.stmt(s)?;
        }
        // Assemble the record: field values (in record order), then the class
        // name, the field-name CSV, and the `is_case` flag.
        let field_names = self.classes[&cd.name].field_names.clone();
        for f in &field_names {
            let place = self.resolve_place(f);
            self.emit_load(place);
        }
        let cn = self.b.add_constant(Value::str(cd.name.clone()));
        self.b.emit(Op::LoadConst(cn), 0);
        let csv = self.b.add_constant(Value::str(field_names.join(",")));
        self.b.emit(Op::LoadConst(csv), 0);
        self.b.emit(
            if cd.is_case {
                Op::LoadTrue
            } else {
                Op::LoadFalse
            },
            0,
        );
        // A `class`/`case class` is not a singleton object.
        self.b.emit(Op::LoadFalse, 0);
        self.b.emit(
            Op::CallBuiltin(crate::host::OBJ_NEW, field_names.len() as u8 + 4),
            0,
        );
        self.pop_unwind_to(self.b.current_pos());
        self.b.emit(Op::ReturnValue, 0);

        self.scope = None;
        self.vals = saved_vals;
        self.lazies = saved_lazies;
        self.widths = saved_widths;
        self.by_name = saved_ctor_by_name;
        Ok(())
    }

    /// The subroutine name a call of `argc` arguments to `owner.method` lands
    /// in, and the name that method's definition registers.
    ///
    /// `Owner$method` for the ordinary case, so the emitted bytecode and every
    /// `Class$name` lookup in `host` are unchanged. When the owner OVERLOADS the
    /// name it is `Owner$method$argc` instead: the subroutine registry is keyed
    /// by name and answers the first entry, so one name for two bodies would
    /// silently strand the second (see [`Compiler::overloads`]).
    ///
    /// Scala resolves an overload by argument TYPE, of which the argument COUNT
    /// is the part this frontend can decide statically — so an `argc` no
    /// overload declares is refused here rather than dispatched into a body that
    /// takes a different number of arguments.
    /// Whether `owner.name(args)` applies the RESULT of a parameterless `def`
    /// rather than calling it with `args`: `def xs = List(10, 20)` called
    /// `xs(1)` is `xs.apply(1)`. A `def f()` given arguments does not compile in
    /// Scala, so a member declaring no parameters can only mean this.
    fn applies_paramless_result(&self, owner: &str, name: &str, args: &[Expr]) -> bool {
        !args.is_empty() && self.member_arity.get(&method_sub_name(owner, name)) == Some(&0)
    }

    fn sub_name(&self, owner: &str, method: &str, argc: usize) -> Result<String, String> {
        let plain = method_sub_name(owner, method);
        let Some(arities) = self.overloads.get(&plain) else {
            return Ok(plain);
        };
        if !arities.contains(&argc) {
            let mut ars = arities.clone();
            ars.sort_unstable();
            let ars: Vec<String> = ars.iter().map(|a| a.to_string()).collect();
            return Err(format!(
                "scalars: no overload of `{owner}.{method}` takes {argc} argument(s) \
                 (it is declared taking {})",
                ars.join(" or ")
            ));
        }
        Ok(format!("{plain}${argc}"))
    }

    /// Emit a class method as the `Class$method` subroutine: an implicit leading
    /// `this` slot, then the declared params; the body compiles with the class's
    /// field set in scope (bare fields resolve to `this.field`).
    fn class_method(&mut self, cd: &ClassDecl, m: &Func) -> Result<(), String> {
        let sub = self.sub_name(&cd.name, &m.name, m.params.len())?;
        let nidx = self.b.add_name(&sub);
        let ip = self.b.current_pos();
        self.b.add_sub_entry(nidx, ip);

        let mut slots = HashMap::new();
        slots.insert("this".to_string(), 0u16);
        let saved_vals = std::mem::take(&mut self.vals);
        // A bare name in a method body resolves to `this.field` before anything
        // outside the class, so the class's own fields shadow an enclosing
        // `lazy val` exactly as the method's parameters do — and a constructor
        // parameter IS a field. Without the field names here,
        // `lazy val v = -7; class C(v: Int) { def q = v * 2 }` read the outer
        // cell and `new C(9).q` answered -14 where the reference answers 18.
        let shadowed: Vec<String> = m
            .params
            .iter()
            .chain(&cd.params)
            .chain(&cd.field_names)
            .cloned()
            .collect();
        let saved_lazies = self.shadow_lazies(&shadowed);
        // A bare field reference inside a method resolves to `this.field`, so the
        // field widths are the method body's starting widths — that is what makes
        // `def twice: Int = n * 2` wrap when `n: Int`.
        let fw = self.class_field_widths(&cd.name);
        let saved_widths = std::mem::replace(&mut self.widths, fw);
        self.vals.insert("this".to_string(), true);
        for (i, p) in m.params.iter().enumerate() {
            slots.insert(p.clone(), (i + 1) as u16);
            self.vals.insert(p.clone(), true);
            // A parameter shadows a field of the same name, so an unannotated one
            // must clear the field's width rather than inherit it.
            match m.sig.get(i).and_then(|s| s.ty.as_deref()) {
                Some(t) => {
                    let w = self.binding_width(Some(t), None);
                    self.widths.insert(p.clone(), w);
                }
                None => {
                    self.widths.remove(p);
                }
            }
        }
        self.scope = Some(Scope {
            slots,
            next_slot: (m.params.len() + 1) as u16,
            boxed: boxed_vars(&m.body, &self.by_name_callees, &self.default_refs),
        });
        // Prologue: args arrive as `[this, p0, …]` (deepest = this); pop reverse.
        for i in (0..=m.params.len()).rev() {
            self.b.emit(Op::SetSlot(i as u16), 0);
        }
        // A captured `var` is read and written through its cell, which the body
        // holds as it would a boxed local of its own.
        for c in cd.captures.iter().filter(|c| c.by_ref) {
            self.emit_field_get_this(&c.name);
            let place = self.declare_place(&c.name);
            self.emit_store(place);
            if let Some(scope) = self.scope.as_mut() {
                scope.boxed.insert(c.name.clone());
            }
        }
        self.emit_f32_params(&m.sig, 1);
        let saved_clauses = self.enter_member_clauses(m, Some(cd));
        let saved_class = self.current_class.take();
        // The field set is the *flattened* one, so a method inherited into a
        // subclass and a trait method alike see every field the instance holds.
        let fields = self
            .classes
            .get(&cd.name)
            .map(|m| {
                m.field_names
                    .iter()
                    .chain(&m.self_fields)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let saved_ret = std::mem::replace(&mut self.ret_conv, declared_conv(m.ret_ty.as_deref()));
        let saved_ret_ty = std::mem::replace(&mut self.ret_ty, m.ret_ty.clone());
        self.current_class = Some((cd.name.clone(), fields));
        self.push_unwind(UnwindKind::Def);
        self.result(&m.body)?;
        self.ret_conv = saved_ret;
        self.ret_ty = saved_ret_ty;
        self.pop_unwind_to(self.b.current_pos());
        self.emit_return_unit(0);
        self.current_class = saved_class;
        self.leave_member_clauses(saved_clauses);

        self.scope = None;
        self.vals = saved_vals;
        self.lazies = saved_lazies;
        self.widths = saved_widths;
        Ok(())
    }

    /// Put a member `def`'s by-name parameters (each a thunk every read forces)
    /// and its implicit clause in scope for its body, answering what
    /// [`Self::leave_member_clauses`] restores.
    fn enter_member_clauses(&mut self, m: &Func, class: Option<&ClassDecl>) -> MemberClauses {
        let thunks = m.params.iter().zip(&m.sig).filter(|(_, s)| s.by_name);
        let by_name = thunks.map(|(p, _)| p.clone()).collect();
        let saved = MemberClauses {
            by_name: std::mem::replace(&mut self.by_name, by_name),
            implicits: self.implicits.clone(),
        };
        if let Some(cd) = class {
            self.push_ctor_implicits(cd);
        }
        self.push_implicit_params(&m.params, &m.sig, m.captured);
        saved
    }

    /// The constructor's implicit parameters are givens throughout the class,
    /// and so are those of the block a local class is declared in.
    fn push_ctor_implicits(&mut self, cd: &ClassDecl) {
        for c in &cd.captures {
            if let (Some(given), Some(ty)) = (&c.given, &c.ty) {
                self.implicits.nest([(given.clone(), ty.clone())]);
            }
        }
        if let Some(clause) = self.ctor_implicits.get(&cd.name) {
            let given = cd.params.iter().zip(&clause.param_tys).skip(clause.first);
            self.implicits
                .nest(given.filter_map(|(p, ty)| Some((p.clone(), ty.clone()?))));
        }
    }

    fn leave_member_clauses(&mut self, saved: MemberClauses) {
        self.by_name = saved.by_name;
        self.implicits = saved.implicits;
    }

    /// Emit an object method as the `Name$method` subroutine (no `this`); the
    /// body compiles with the object's `val`s reachable as `Name.val` globals.
    fn object_method(&mut self, od: &ObjectDecl, m: &Func) -> Result<(), String> {
        let sub = self.sub_name(&od.name, &m.name, m.params.len())?;
        let nidx = self.b.add_name(&sub);
        let ip = self.b.current_pos();
        self.b.add_sub_entry(nidx, ip);

        let mut slots = HashMap::new();
        let saved_vals = std::mem::take(&mut self.vals);
        let saved_lazies = self.shadow_lazies(&m.params);
        let saved_widths = std::mem::take(&mut self.widths);
        for (i, p) in m.params.iter().enumerate() {
            slots.insert(p.clone(), i as u16);
            self.vals.insert(p.clone(), true);
            // Scala requires a type on every parameter, so an object method's
            // body knows its own widths — the same rule `function_body` and
            // `class_method` apply. Without it an `object`'s methods were the
            // one body shape in the program where a declared `Long`, `Int` or
            // `Float` parameter was analysed as unproven.
            if let Some(t) = m.sig.get(i).and_then(|s| s.ty.as_deref()) {
                self.widths
                    .insert(p.clone(), self.binding_width(Some(t), None));
            }
        }
        self.scope = Some(Scope {
            slots,
            next_slot: m.params.len() as u16,
            boxed: boxed_vars(&m.body, &self.by_name_callees, &self.default_refs),
        });
        for i in (0..m.params.len()).rev() {
            self.b.emit(Op::SetSlot(i as u16), 0);
        }
        self.emit_f32_params(&m.sig, 0);
        let saved_clauses = self.enter_member_clauses(m, None);
        let saved_obj = self.current_object.take();
        let saved_ret = std::mem::replace(&mut self.ret_conv, declared_conv(m.ret_ty.as_deref()));
        let saved_ret_ty = std::mem::replace(&mut self.ret_ty, m.ret_ty.clone());
        self.current_object = Some(od.name.clone());
        self.push_unwind(UnwindKind::Def);
        self.result(&m.body)?;
        self.ret_conv = saved_ret;
        self.ret_ty = saved_ret_ty;
        self.pop_unwind_to(self.b.current_pos());
        self.emit_return_unit(0);
        self.current_object = saved_obj;
        self.leave_member_clauses(saved_clauses);

        self.scope = None;
        self.vals = saved_vals;
        self.lazies = saved_lazies;
        self.widths = saved_widths;
        Ok(())
    }

    /// Evaluate `e` as a value of type `ty`, which [`crate::expected`] found it
    /// typed by: a numeric one is converted from a narrower type.
    fn expr_as(&mut self, e: &Expr, ty: &str, line: u32) -> Result<(), String> {
        let own = self.shape(e);
        match (ty, own.as_deref()) {
            ("Long" | "Double" | "Float", Some(own)) if own == ty => self.expr(e),
            ("Double" | "Float", _) => {
                self.expr(e)?;
                if let Some(conv) = declared_conv(Some(ty)) {
                    self.emit_conv(&conv, line);
                }
                Ok(())
            }
            ("Long", Some("Char")) => self.method(e, "toLong", &[], line),
            _ => self.expr(e),
        }
    }

    /// Lower a named call that is not a user `def` (those are resolved to a
    /// direct `Op::Call` earlier). Two shapes reach here:
    ///
    /// * `__rust_compile("<b64>", line)` — the desugar target of a `rust { ... }`
    ///   block. Compile the base64 body string and hand it to the FFI-compile
    ///   builtin; the call evaluates to `Unit`.
    /// * an FFI-exported bareword (`add(2, 3)`) — only when the program carries a
    ///   `rust { ... }` block. Push the args (deepest first) and the name, then
    ///   dispatch by name through the FFI-call builtin. Without any FFI block, an
    ///   unknown call is a compile-time error, preserving the normal diagnostic.
    fn call(&mut self, name: &str, args: &[Expr], line: u32) -> Result<(), String> {
        // `summon[T]` — fetch the given of type `T`. The type arrived as the
        // one argument (see `crate::parser::SUMMON`), because it IS the
        // argument here rather than an erased annotation.
        // `LazyList(1, 2, 3)` — the literal, which parses as a call on the
        // companion's name.
        if (name == "LazyList" || name == "Stream") && !self.classes.contains_key(name) {
            let mut a = args.to_vec();
            let tag = if name == "Stream" {
                "st:empty"
            } else {
                "empty"
            };
            a.push(Expr::Str(tag.to_string()));
            for e in &a {
                self.expr(e)?;
            }
            self.b.emit(
                Op::CallBuiltin(crate::host::LAZYLIST_NEW, a.len() as u8),
                line,
            );
            return Ok(());
        }
        if name == crate::parser::ENUM_VAL_CALL || name == crate::parser::ENUM_OP_CALL {
            for e in args {
                self.expr(e)?;
            }
            let id = if name == crate::parser::ENUM_VAL_CALL {
                crate::host::ENUM_NEW
            } else {
                crate::host::ENUM_OP
            };
            self.b.emit(Op::CallBuiltin(id, args.len() as u8), line);
            return Ok(());
        }
        if name == LAZYLIST_CALL {
            for e in args {
                self.expr(e)?;
            }
            self.b.emit(
                Op::CallBuiltin(crate::host::LAZYLIST_NEW, args.len() as u8),
                line,
            );
            return Ok(());
        }
        if name == crate::parser::CLASSOF {
            if let [ty @ Expr::Str(text)] = args {
                // Whether the type is one the program declares, which only the
                // compiler knows for certain.
                let base = text.split('[').next().unwrap_or(text).trim();
                let user = self.classes.contains_key(base);
                self.expr(ty)?;
                self.b.emit(Op::LoadInt(i64::from(user)), line);
                self.b.emit(Op::CallBuiltin(crate::host::CLASS_OF, 2), line);
                return Ok(());
            }
        }
        if name == MEMBER_SOFT_CALL {
            if let [recv, Expr::Str(member), rest @ ..] = args {
                return self.emit_method_builtin(
                    recv,
                    member,
                    rest,
                    line,
                    crate::host::MEMBER_SOFT,
                );
            }
        }
        if name == crate::parser::TYPE_APPLY {
            if let [call, Expr::Str(targs)] = args {
                let filled = self.instance_call(call, targs, line);
                let call = self.typed_arguments(filled.as_ref().unwrap_or(call), targs, line);
                return self.expr(&call);
            }
        }
        if name == crate::parser::CONTEXT_LITERAL {
            return self.expr(&args[0]);
        }
        if name == crate::parser::BOUNDARY_LABEL {
            return self.break_label(args.first(), line);
        }
        if let (crate::parser::GIVEN_MARK, [Expr::Var(given), Expr::Str(ty), outer @ ..]) =
            (name, args)
        {
            let given = (given.clone(), ty.clone());
            if outer.is_empty() {
                self.implicits.nest([given]);
            } else {
                self.implicits.nest_outside(given);
            }
            self.emit_unit(line);
            return Ok(());
        }
        // `(e, "T")` — `e`, its type known only to the type naming.
        if name == crate::parser::TYPED {
            if let [f @ Expr::Lambda { .. }, Expr::Str(ty)] = args {
                let widths = self.function_param_widths(ty);
                let saved = std::mem::replace(&mut self.lambda_param_widths, widths);
                let r = self.expr(f);
                self.lambda_param_widths = saved;
                return r;
            }
            if let [e, Expr::Str(ty)] = args {
                return self.expr_as(e, ty, line);
            }
            return self.expr(&args[0]);
        }
        if name == crate::parser::ANY_WIDEN {
            if let [e] = args {
                self.expr(e)?;
                if let Some(b) = self.any_box(e) {
                    self.b
                        .emit(Op::LoadInt(i64::from(u32::from(b.code()))), line);
                    self.b.emit(Op::CallBuiltin(crate::host::BOX_ANY, 2), line);
                }
                return Ok(());
            }
        }
        if name == crate::parser::ANY_WIDEN_ELEMS {
            if let [e, code] = args {
                self.expr(e)?;
                self.expr(code)?;
                self.b
                    .emit(Op::CallBuiltin(crate::host::BOX_ELEMS, 2), line);
                return Ok(());
            }
        }
        if name == MEMBER_HAS_CALL {
            if let [recv, member @ Expr::Str(_)] = args {
                self.expr(recv)?;
                self.expr(member)?;
                self.b
                    .emit(Op::CallBuiltin(crate::host::HAS_MEMBER, 2), line);
                return Ok(());
            }
        }
        if name == MEMBER_MISSED_CALL && args.is_empty() {
            self.b
                .emit(Op::CallBuiltin(crate::host::NO_MEMBER_TEST, 0), line);
            return Ok(());
        }
        if name == crate::parser::ORDERING_REG {
            if let [inst, Expr::Str(class)] = args {
                self.expr(inst)?;
                let k = self.b.add_constant(Value::str(class.clone()));
                self.b.emit(Op::LoadConst(k), line);
                self.b.emit(Op::CallBuiltin(crate::host::ORD_REG, 2), line);
                return Ok(());
            }
        }
        if name == crate::parser::SUMMON {
            if let [Expr::Str(ty)] = args {
                // With no given of the type in scope, `Ordering[T]` still resolves:
                // to the standard library's instance in `Ordering`'s companion.
                let found = self
                    .resolve_implicit(ty, line)
                    .or_else(|e| library_instance(ty).ok_or(e))?;
                return self.expr(&found);
            }
        }
        // A synthetic range-materialization call emitted by `desugar_for` for a
        // range generator appearing in a collection comprehension.
        if name == RANGE_LIST_CALL {
            for a in args {
                self.expr(a)?;
            }
            self.b
                .emit(Op::CallBuiltin(crate::host::RANGE_LIST, 3), line);
            return Ok(());
        }
        // `Range(a, b)` / `Range(a, b, step)` — the `Range` companion's `apply`,
        // spelled as the call it looks like. Skipped when the program binds
        // `Range` itself, so a user `def Range` or `case class Range` still wins.
        if name == "Range"
            && !self.func_arity.contains_key(name)
            && !self.classes.contains_key(name)
        {
            if let Some(e) = range_factory("apply", args, line) {
                return self.expr(&e);
            }
        }

        // `Option(x)` — the factory whose `null` case is `None`. Only when the
        // program has not bound `Option` itself.
        if name == "Option"
            && args.len() == 1
            && !self.func_arity.contains_key(name)
            && !self.classes.contains_key(name)
        {
            self.expr(&args[0])?;
            self.b
                .emit(Op::CallBuiltin(crate::host::MAKE_OPTION, 1), line);
            return Ok(());
        }
        // The `scala.util.Using` desugar's library steps.
        let using_step = match name {
            crate::parser::USING_SUPPRESS => Some(crate::host::USING_SUPPRESS),
            crate::parser::USING_MANAGER => Some(crate::host::USING_MANAGER),
            crate::parser::USING_RELEASE => Some(crate::host::USING_RELEASE),
            _ => None,
        };
        // `StringContext(parts…)` — what a custom interpolator `id"…"` is
        // applied to.
        if name == "StringContext"
            && self.is_library_name(name)
            && !self.func_arity.contains_key(name)
            && spread_operand(args).is_none()
        {
            for a in args {
                self.expr(a)?;
            }
            let argc = u8::try_from(args.len())
                .map_err(|_| format!("scalars: too many arguments on line {line}"))?;
            self.b.emit(
                Op::CallBuiltin(crate::host::MAKE_STRING_CONTEXT, argc),
                line,
            );
            return Ok(());
        }
        if name == crate::parser::NUMERIC_INSTANCE {
            for a in args {
                self.expr(a)?;
            }
            self.b
                .emit(Op::CallBuiltin(crate::host::MAKE_NUMERIC, 2), line);
            return Ok(());
        }
        if let Some(id) = using_step {
            for a in args {
                self.expr(a)?;
            }
            self.b.emit(Op::CallBuiltin(id, args.len() as u8), line);
            return Ok(());
        }
        // `TreeSet(…)(using ord)` — the collection rebuilt under `ord`.
        if name == crate::parser::WITH_ORDERING {
            // A sorted set/map literal hands over its elements in SOURCE order
            // beside the empty collection: which of two elements the ordering
            // calls equal survives is the first inserted, and building the
            // literal first would have kept the naturally-first instead.
            if let [lit, ord] = args {
                let sorted_tree = |c: &str| {
                    matches!(
                        c.rsplit('.').next(),
                        Some("TreeSet" | "TreeMap" | "SortedSet" | "SortedMap")
                    )
                };
                let parts: Option<(String, &[Expr])> = match lit {
                    Expr::Collection { ctor, elems, .. } if sorted_tree(ctor) => {
                        Some((ctor.clone(), elems))
                    }
                    Expr::Method {
                        recv, name, args, ..
                    } if mutable_module(recv) => mutable_ctor(name)
                        .filter(|c| sorted_tree(c))
                        .map(|c| (c.to_string(), args.as_slice())),
                    _ => None,
                };
                if let Some((ctor, elems)) = parts.filter(|(_, e)| !e.is_empty()) {
                    self.collection(&ctor, &[])?;
                    self.collection("List", elems)?;
                    self.expr(ord)?;
                    self.b
                        .emit(Op::CallBuiltin(crate::host::WITH_ORDERING, 3), line);
                    return Ok(());
                }
            }
            for a in args {
                self.expr(a)?;
            }
            self.b
                .emit(Op::CallBuiltin(crate::host::WITH_ORDERING, 2), line);
            return Ok(());
        }
        // `new java.util.ArrayList[T](…)` — the class name, then the arguments.
        if name == crate::parser::JAVA_NEW {
            for a in args {
                self.expr(a)?;
            }
            let argc = u8::try_from(args.len())
                .map_err(|_| format!("scalars: too many arguments on line {line}"))?;
            self.b
                .emit(Op::CallBuiltin(crate::host::JAVA_NEW, argc), line);
            return Ok(());
        }
        // `new Array[T](n)` — the length and the element-type name.
        if name == crate::parser::NEW_ARRAY {
            for a in args {
                self.expr(a)?;
            }
            self.b
                .emit(Op::CallBuiltin(crate::host::ARRAY_FILL, 2), line);
            return Ok(());
        }
        if name == RUST_COMPILE {
            // Only the base64 body (first arg) is needed; the line arg is dropped.
            if let Some(body) = args.first() {
                self.expr(body)?;
                self.b
                    .emit(Op::CallBuiltin(crate::host::FFI_COMPILE, 1), line);
            } else {
                self.b.emit(Op::LoadUndef, line);
            }
            return Ok(());
        }
        // `Class(args)` — a `case class` companion `apply` (construct without
        // `new`) / built-in `Some(v)`. A plain class's bare `PlainClass(args)`
        // is Scala 3's creator application, resolved last (below).
        // `Pt(…)` where `Pt`'s companion declares `apply` is that `apply`: always
        // for a plain class, and for a case class whenever the arity is not the
        // constructor's (the synthesized `apply` keeps the constructor's).
        if let Some(obj) = self.companions.get(name).cloned() {
            let declares_apply = self
                .objects
                .get(&obj)
                .is_some_and(|m| m.methods.contains("apply"));
            let ctor_arity = self
                .classes
                .get(name)
                .filter(|m| m.is_case)
                .map(|m| m.arity);
            if declares_apply && ctor_arity != Some(args.len()) {
                return self.method(&Expr::Var(obj), "apply", args, line);
            }
        }
        if self.classes.get(name).is_some_and(|m| m.is_case) {
            return self.construct(name, args, line);
        }
        // `BigInt(x)` / `BigInt("…")` — `scala.math.BigInt.apply`, unless the
        // program declares something of that name itself.
        if (name == "BigInt" || name == "BigDecimal")
            && !self.classes.contains_key(name)
            && !self.func_arity.contains_key(name)
        {
            return self.method(&Expr::Var(name.to_string()), "apply", args, line);
        }
        // An unqualified method call inside a class method (`m(x)` == `this.m(x)`).
        if let Some((cname, _)) = self.current_class.clone() {
            if self.class_defines_method(&cname, name) {
                let key = self.classes.get(&cname).and_then(|meta| {
                    std::iter::once(&cname)
                        .chain(meta.supers.iter())
                        .map(|o| method_sub_name(o, name))
                        .find(|k| self.func_sig.contains_key(k))
                });
                if let Some(key) = key {
                    let this = Expr::Var("this".to_string());
                    if let Some(r) = self.adapt_member_call(&key, &this, name, args, line) {
                        return r;
                    }
                }
                let targets = self.method_index.get(name).cloned().unwrap_or_default();
                let typed = self.member_literals(&self.self_type(&cname), name, args);
                return self.dispatch_instance_method(
                    &Expr::Var("this".to_string()),
                    name,
                    typed.as_deref().unwrap_or(args),
                    &targets,
                    line,
                );
            }
        }
        // An unqualified method call inside an object method (`m(x)` == `Obj.m(x)`).
        if let Some(obj) = self.current_object.clone() {
            if self
                .objects
                .get(&obj)
                .is_some_and(|meta| meta.methods.contains(name))
            {
                if self.applies_paramless_result(&obj, name, args) {
                    let call = Expr::Call {
                        name: name.to_string(),
                        args: Vec::new(),
                        line,
                    };
                    return self.method(&call, "apply", args, line);
                }
                let key = method_sub_name(&obj, name);
                if self.func_sig.contains_key(&key) {
                    let recv = Expr::Var(obj.clone());
                    if let Some(r) = self.adapt_member_call(&key, &recv, name, args, line) {
                        return r;
                    }
                }
                let typed = self.member_literals(&obj, name, args);
                for a in typed.as_deref().unwrap_or(args) {
                    self.expr(a)?;
                }
                let sub = self.sub_name(&obj, name, args.len())?;
                let nidx = self.b.add_name(&sub);
                self.b.emit(Op::Call(nidx, args.len() as u8), line);
                return Ok(());
            }
        }
        // A call to a user-defined `def`: push args (deepest first) and jump into
        // the function's `sub_entry` frame. The callee prologue pops these args
        // into its slots (see `function_body`).
        if self.func_arity.contains_key(name) {
            if let Some(e) = self.implicit_ambiguity(name, args, line) {
                return Err(e);
            }
            // A parameterless `def` given an argument list is an APPLICATION of
            // its result: `def xs = List(10, 20); xs(1)` is `xs.apply(1)`, 20.
            // (`def f()` given arguments does not compile in Scala, so a `def`
            // with no written parameters can only mean this.) The trailing
            // capture arguments `crate::resolve` appended stay with the call.
            if let Some((params, _, captured)) = self.func_sig.get(name) {
                let written = args.len().saturating_sub(*captured);
                if params.len() == *captured && written > 0 {
                    let call = Expr::Call {
                        name: name.to_string(),
                        args: args[written..].to_vec(),
                        line,
                    };
                    return self.method(&call, "apply", &args[..written], line);
                }
            }
            // An UNDER-applied `def` is not a call — it is the function of the
            // parameters that were not supplied. `def add(a: Int)(b: Int)`
            // called `add(10)` is `b => add(10, b)`, and `add(10) _` is the
            // same thing spelled out.
            if let Some(eta) = self.eta_partial(name, args, line) {
                return self.expr(&eta);
            }
            let (args, defaulted) = self.adapt_args(name, args, line)?;
            let rebound = self.rebind_defaults(name, &args, &defaulted, None, |full| Expr::Call {
                name: name.to_string(),
                args: full,
                line,
            });
            if let Some(e) = rebound {
                return self.expr(&e);
            }
            for a in &args {
                self.expr(a)?;
            }
            let nidx = self.b.add_name(name);
            self.b.emit(Op::Call(nidx, args.len() as u8), line);
            return Ok(());
        }
        // A call on a bound name that is not a `def` is an `apply`: the value is a
        // function (`f(x)`), a `List`/`Tuple` (`xs(i)` indexing), or a `Map`
        // (`m(k)` lookup). Load the value, push the args, and dispatch via APPLY.
        // `vals` covers the body being compiled and `scope.slots` its frame
        // (parameters, locals, and the captures a closure was given a slot for);
        // `global_binds` covers a TOP-LEVEL binding read from inside a nested
        // body, which is neither.
        let is_bound = self.vals.contains_key(name)
            || self
                .scope
                .as_ref()
                .is_some_and(|s| s.slots.contains_key(name))
            || self.global_binds.contains(name);
        if is_bound {
            // `m(i, j)` on an instance is its class's own `apply`.
            let callee = Expr::Var(name.to_string());
            if let Some(class) = self.class_of(&callee) {
                if self.class_defines_method(&class, "apply") {
                    return self.method(&callee, "apply", args, line);
                }
            }
            // `body(x)` on a context function parameter applies what it answers;
            // `body(using c)` passes its given, which the load below does.
            if self.by_name.contains(name) {
                let ty = self.widths.get(name).and_then(|w| w.ty.as_deref());
                let explicit = ty
                    .and_then(crate::parser::context_function)
                    .is_some_and(|(ts, r)| ts.len() == args.len() && !r.contains("=>"));
                if !explicit {
                    return self.method(&callee, "apply", args, line);
                }
            }
            let place = self.resolve_place(name);
            self.emit_load(place);
            // A `lazy val` holding a function (`lazy val g: Int => Int = …`)
            // is forced before it is applied, as every other read forces it.
            if self.lazies.contains(name) {
                self.b.emit(Op::CallBuiltin(crate::host::LAZY_FORCE, 1), 0);
            }
            for a in args {
                self.expr(a)?;
            }
            self.b
                .emit(Op::CallBuiltin(crate::host::APPLY, args.len() as u8), line);
            return Ok(());
        }
        // A FIELD applied inside its class's method — `data(i)` is
        // `this.data.apply(i)` — or an object's `val` inside the object's own.
        let class_field = self
            .current_class
            .as_ref()
            .is_some_and(|(_, fields)| fields.contains(name));
        let object_val = self
            .current_object
            .as_ref()
            .and_then(|o| {
                self.objects
                    .get(o)
                    .map(|m| (o.clone(), m.vals.contains(name)))
            })
            .filter(|(_, has)| *has)
            .map(|(o, _)| o);
        if class_field || object_val.is_some() {
            match object_val {
                Some(obj) if !class_field => {
                    let g = self.b.add_name(&object_field_global(&obj, name));
                    self.b.emit(Op::GetVar(g), line);
                }
                _ => self.emit_field_get_this(name),
            }
            for a in args {
                self.expr(a)?;
            }
            self.b
                .emit(Op::CallBuiltin(crate::host::APPLY, args.len() as u8), line);
            return Ok(());
        }
        // `M(args)` where `M` is a singleton `object` declaring `apply`.
        if self
            .objects
            .get(name)
            .is_some_and(|m| m.methods.contains("apply"))
        {
            return self.method(&Expr::Var(name.to_string()), "apply", args, line);
        }
        // An `import`'s named selector, which every binding above has now had
        // its chance to shadow.
        if let Some(q) = self.imported(name, args, line) {
            return self.expr(&q);
        }
        // `Predef.identity(e)` is `e`; every binding above has had its chance
        // to shadow it.
        // `locally { … }` is `identity` for a block.
        if matches!(name, "identity" | "locally") && args.len() == 1 {
            return self.expr(&args[0]);
        }
        // A case class's synthesized `copy`, called on itself.
        if name == "copy" && self.current_class.is_some() {
            let updates = args
                .iter()
                .map(|a| match a {
                    Expr::NamedArg { name, value } => (Some(name.clone()), (**value).clone()),
                    positional => (None, positional.clone()),
                })
                .collect();
            return self.expr(&Expr::Copy {
                recv: Box::new(Expr::Var("this".to_string())),
                updates,
                line,
            });
        }
        // `C(args)` for a PLAIN class is `new C(args)`: Scala 3's creator
        // application (a constructor proxy on the companion). Scala adds the
        // proxy only where no term `C` exists, so it is the last binding tried,
        // after every method, local, companion `apply` and import above. A
        // trait has no constructor to proxy.
        if name == "String" || self.classes.get(name).is_some_and(|m| !m.is_trait) {
            return self.construct(name, args, line);
        }
        // `Tuple1(a)` … `Tuple22(…)` — the case-class `apply` of `scala.TupleN`,
        // which builds the same value as the literal `(a, b)`. `Tuple1` has no
        // literal spelling (`(a)` is just `a`) but is the same kind of value,
        // printed `(a)`.
        if name
            .strip_prefix("Tuple")
            .and_then(|n| n.parse::<usize>().ok())
            .is_some_and(|n| (1..=22).contains(&n) && n == args.len())
        {
            return self.expr(&Expr::Tuple(args.to_vec()));
        }
        if !self.has_ffi {
            return Err(format!("scalars: not found: {name} (line {line})"));
        }
        for a in args {
            self.expr(a)?;
        }
        let c = self.b.add_constant(Value::str(name.to_string()));
        self.b.emit(Op::LoadConst(c), line);
        // argc is the arg count plus one (the name) — see `host::b_ffi_call`.
        self.b.emit(
            Op::CallBuiltin(crate::host::FFI_CALL, args.len() as u8 + 1),
            line,
        );
        Ok(())
    }

    // ── name resolution (frame slots inside a `def`, globals at top level) ──

    /// Resolve a name that already exists (a read, or an assignment target). A
    /// function-local slot wins; otherwise it is a global.
    /// A `Char`-endpoint range (`'a' to 'e'`) is Scala's `NumericRange[Char]`,
    /// which this frontend does not build: the endpoints would be read as
    /// integers and the range would come out silently wrong (`List(0)`, size 1)
    /// rather than as the characters. Reject it, per the rule that an
    /// unsupported construct is an error and never a mis-run.
    fn reject_char_range(start: &Expr, end: &Expr) -> Result<(), String> {
        if matches!(start, Expr::Char(_)) || matches!(end, Expr::Char(_)) {
            return Err(
                "scalars: a Char range (`'a' to 'z'`) is not modeled — its NumericRange[Char] \
                 has no representation here"
                    .to_string(),
            );
        }
        Ok(())
    }

    fn resolve_place(&mut self, name: &str) -> Place {
        if let Some(scope) = &self.scope {
            if let Some(&slot) = scope.slots.get(name) {
                return Place::Slot(slot);
            }
        }
        Place::Global(self.b.add_name(name))
    }

    /// Introduce a fresh binding (`val`/`var`/`for` local). Inside a function it
    /// takes a new frame slot (reusing the name's slot if it was already bound,
    /// matching slice-1's flat, no-block-scope model); at top level it is a
    /// global.
    fn declare_place(&mut self, name: &str) -> Place {
        // A new binding SHADOWS an enclosing `lazy val` of the same name, and a
        // read of the shadowing binding is an ordinary load rather than a force.
        // [`Compiler::var_ref`] answers `lazies` before it looks at anything
        // else, so the name has to leave that set the moment something else
        // claims it; the `lazy val` arm of [`Compiler::stmt`] re-inserts after
        // its own `declare_place`, so a lazy binding still registers itself.
        self.lazies.remove(name);
        if let Some(scope) = &mut self.scope {
            if let Some(&slot) = scope.slots.get(name) {
                return Place::Slot(slot);
            }
            let slot = scope.next_slot;
            scope.next_slot += 1;
            scope.slots.insert(name.to_string(), slot);
            return Place::Slot(slot);
        }
        self.global_binds.insert(name.to_string());
        Place::Global(self.b.add_name(name))
    }

    /// Whether `name` is a boxed local of the current frame (see [`Scope::boxed`]).
    fn is_boxed(&self, name: &str) -> bool {
        self.scope.as_ref().is_some_and(|s| s.boxed.contains(name))
    }

    fn emit_load(&mut self, p: Place) {
        match p {
            Place::Slot(s) => self.b.emit(Op::GetSlot(s), 0),
            Place::Global(i) => self.b.emit(Op::GetVar(i), 0),
        };
    }

    /// Store each top-level binding's JVM field default before the entry body
    /// runs — see the call site.
    ///
    /// The width analysis cannot answer this: [`NumTy`] distinguishes `Int` from
    /// `Long` and nothing else, so it has no way to say `0.0` or `false`. The
    /// DECLARED TYPE does, and it is already on the statement (`Local::ty`,
    /// retained "for diagnostics"); an unannotated binding falls back to the
    /// shape of its initializer, which is what Scala's own inference would have
    /// read. A binding neither annotated nor obviously typed keeps `null`, which
    /// is both the previous behaviour and the right answer for every reference
    /// type.
    ///
    /// Only the ENTRY body gets this. A `val` inside a `def` is a local, and
    /// Scala rejects a forward reference to one outright ("forward reference to
    /// later extends over the definition of later"), so there is no default to
    /// reproduce.
    fn emit_field_defaults(&mut self, body: &[Stmt]) {
        for s in body {
            let StmtKind::Local { name, ty, init, .. } = &s.kind else {
                continue;
            };
            let Some((op, is_char)) = field_default(ty.as_deref(), init.as_ref()) else {
                continue;
            };
            let place = self.declare_place(name);
            self.b.emit(op, s.line);
            if is_char {
                self.b
                    .emit(Op::CallBuiltin(crate::host::CHAR_NEW, 1), s.line);
            }
            self.emit_store(place);
        }
    }

    /// Run the singleton `obj`'s initializer if it has not run yet — the
    /// first-access check the JVM makes before touching an `object`. Nothing is
    /// emitted for an object initialized eagerly, nor inside the object itself,
    /// which is already initialized (or initializing) by the time its own code
    /// runs.
    fn emit_object_guard(&mut self, obj: &str) {
        if !self.lazy_objects.contains(obj) || self.current_object.as_deref() == Some(obj) {
            return;
        }
        let flag = self.b.add_name(&format!("{obj}$init"));
        self.b.emit(Op::GetVar(flag), 0);
        let j = self.b.emit(Op::JumpIfTrue(0), 0);
        let sub = self.b.add_name(&format!("{obj}$clinit"));
        self.b.emit(Op::Call(sub, 0), 0);
        self.b.emit(Op::Pop, 0);
        let done = self.b.current_pos();
        self.b.patch_jump(j, done);
    }

    /// Emit the `Obj$clinit` subroutine of a lazily initialized object (see
    /// [`Compiler::lazy_objects`]). The `Obj$init` flag is set FIRST, so a
    /// cyclic access from inside the initializer reads the fields as they stand
    /// — their type's default until assigned — as a JVM class initializer
    /// re-entered on its own thread does. An initializer that raises leaves the
    /// object FAILED: the exception leaves wrapped in an
    /// `ExceptionInInitializerError` (an `Error` leaves as it is), and every
    /// later access raises `NoClassDefFoundError`.
    fn object_clinit(&mut self, od: &ObjectDecl) -> Result<(), String> {
        let nidx = self.b.add_name(&format!("{}$clinit", od.name));
        let ip = self.b.current_pos();
        self.b.add_sub_entry(nidx, ip);
        let name = self.b.add_constant(Value::str(od.name.clone()));
        let failed = self.b.add_name(&format!("{}$failed", od.name));
        self.b.emit(Op::GetVar(failed), 0);
        let j_fresh = self.b.emit(Op::JumpIfFalse(0), 0);
        self.b.emit(Op::LoadConst(name), 0);
        self.b.emit(Op::CallBuiltin(crate::host::OBJ_NCDFE, 1), 0);
        self.b.emit(Op::Pop, 0);
        self.emit_return_unit(0);
        let fresh = self.b.current_pos();
        self.b.patch_jump(j_fresh, fresh);
        let flag = self.b.add_name(&format!("{}$init", od.name));
        self.b.emit(Op::LoadTrue, 0);
        self.b.emit(Op::SetVar(flag), 0);
        for s in &od.body {
            let StmtKind::Local { name, ty, init, .. } = &s.kind else {
                continue;
            };
            let Some((op, is_char)) = field_default(ty.as_deref(), init.as_ref()) else {
                continue;
            };
            self.b.emit(op, s.line);
            if is_char {
                self.b
                    .emit(Op::CallBuiltin(crate::host::CHAR_NEW, 1), s.line);
            }
            let g = self.b.add_name(&object_field_global(&od.name, name));
            self.b.emit(Op::SetVar(g), 0);
        }
        // Without a `try` anywhere in the program nothing can catch the
        // failure, so it aborts the run where it is raised.
        if !self.has_try {
            self.object_inits(od)?;
            self.adopt_object_record(od);
            self.emit_return_unit(0);
            return Ok(());
        }
        self.b.emit(Op::CallBuiltin(crate::host::EXC_ENTER, 0), 0);
        self.b.emit(Op::Pop, 0);
        let saved_unwind = std::mem::take(&mut self.unwind);
        self.push_unwind(UnwindKind::Try);
        self.object_inits(od)?;
        self.unwind_check();
        self.adopt_object_record(od);
        self.unwind_check();
        self.b.emit(Op::CallBuiltin(crate::host::EXC_EXIT, 0), 0);
        self.b.emit(Op::Pop, 0);
        self.emit_return_unit(0);
        let dispatch = self.b.current_pos();
        self.pop_unwind_to(dispatch);
        self.unwind = saved_unwind;
        self.b.emit(Op::CallBuiltin(crate::host::EXC_EXIT, 0), 0);
        self.b.emit(Op::Pop, 0);
        self.b.emit(Op::LoadTrue, 0);
        self.b.emit(Op::SetVar(failed), 0);
        self.b.emit(Op::LoadFalse, 0);
        self.b.emit(Op::SetVar(flag), 0);
        self.b.emit(Op::LoadConst(name), 0);
        self.b
            .emit(Op::CallBuiltin(crate::host::OBJ_INIT_FAIL, 1), 0);
        self.b.emit(Op::Pop, 0);
        self.emit_return_unit(0);
        Ok(())
    }

    fn emit_store(&mut self, p: Place) {
        match p {
            Place::Slot(s) => self.b.emit(Op::SetSlot(s), 0),
            Place::Global(i) => self.b.emit(Op::SetVar(i), 0),
        };
    }

    // ── user-defined functions ──────────────────────────────────────────────

    /// Lower one `def` body: register its `sub_entry`, bind parameters to the
    /// first frame slots via a pop-into-slot prologue, compile the body in
    /// tail position (its last expression is the result), and emit a trailing
    /// `Return` so a body that falls off the end yields `Unit`.
    fn function_body(&mut self, f: &Func) -> Result<(), String> {
        let nidx = self.b.add_name(&f.name);
        let ip = self.b.current_pos();
        self.b.add_sub_entry(nidx, ip);

        // Enter a fresh function scope (params occupy slots `0..arity`). Save and
        // clear `vals` so val-immutability is tracked per function body.
        let mut slots = HashMap::new();
        let saved_vals = std::mem::take(&mut self.vals);
        let saved_lazies = self.shadow_lazies(&f.params);
        let saved_widths = std::mem::take(&mut self.widths);
        for (i, p) in f.params.iter().enumerate() {
            slots.insert(p.clone(), i as u16);
            // Scala method parameters are `val`s — reassigning one is an error.
            // A by-reference capture is the enclosing frame's `var`, though.
            let by_ref = f.sig.get(i).is_some_and(|s| s.by_ref);
            if !by_ref {
                self.vals.insert(p.clone(), true);
            }
            // Scala requires a type on every `def` parameter, so this is the one
            // place inside a function body where numeric widths are always known.
            if let Some(t) = f.sig.get(i).and_then(|s| s.ty.as_deref()) {
                self.widths
                    .insert(p.clone(), self.binding_width(Some(t), None));
            }
        }
        // A by-reference capture arrives as the enclosing binding's cell, so it
        // is read and written through it like any boxed local.
        let mut boxed = boxed_vars(&f.body, &self.by_name_callees, &self.default_refs);
        boxed.extend(
            f.params
                .iter()
                .zip(&f.sig)
                .filter(|(_, s)| s.by_ref)
                .map(|(p, _)| p.clone()),
        );
        self.scope = Some(Scope {
            slots,
            next_slot: f.params.len() as u16,
            boxed,
        });
        // This body's by-name parameters hold thunks; every read forces one.
        let saved_by_name = std::mem::replace(
            &mut self.by_name,
            f.params
                .iter()
                .zip(&f.sig)
                .filter(|(_, s)| s.by_name)
                .map(|(p, _)| p.clone())
                .collect(),
        );

        // Prologue: args arrive on the stack (deepest = param 0). Pop them into
        // their slots in reverse so each parameter lands in its own slot.
        for i in (0..f.params.len()).rev() {
            self.b.emit(Op::SetSlot(i as u16), 0);
        }
        self.emit_f32_params(&f.sig, 0);
        // A `using` parameter IS a given inside the body: `def show2[A: Sh](x:
        // A) = summon[Sh[A]].sh(x)` resolves `Sh[A]` to the evidence parameter
        // it was handed, not to anything in the enclosing scope — where `A` is
        // not even known. Scoped like `widths`: pushed here, restored on exit.
        let saved_implicits = self.implicits.clone();
        self.push_implicit_params(&f.params, &f.sig, f.captured);

        let saved_ret = std::mem::replace(&mut self.ret_conv, declared_conv(f.ret_ty.as_deref()));
        let saved_ret_ty = std::mem::replace(&mut self.ret_ty, f.ret_ty.clone());
        self.push_unwind(UnwindKind::Def);
        self.result(&f.body)?;
        self.ret_conv = saved_ret;
        self.ret_ty = saved_ret_ty;
        self.pop_unwind_to(self.b.current_pos());
        // A body that returned on every path never reaches here; one that fell
        // through (e.g. ends in a loop) returns `Unit`.
        self.emit_return_unit(0);

        self.scope = None;
        self.vals = saved_vals;
        self.lazies = saved_lazies;
        self.widths = saved_widths;
        self.by_name = saved_by_name;
        self.implicits = saved_implicits;
        Ok(())
    }

    /// Take [`Self::lazies`] into a body whose parameters may SHADOW an
    /// enclosing `lazy val`, returning the set to restore on the way out.
    ///
    /// The set cannot simply be cleared on entry: a lambda body legitimately
    /// reads an enclosing `lazy val`, and clearing would load its cell instead
    /// of forcing it. Only the names this body rebinds are removed.
    ///
    /// Without this, `lazy val a = 5` followed by `def f(a: Int = 1) = a * 10`
    /// compiled the parameter read as a force of a cell that was never there
    /// and the body multiplied `null`.
    fn shadow_lazies(&mut self, params: &[String]) -> HashSet<String> {
        if self.lazies.is_empty() {
            return HashSet::new();
        }
        let saved = self.lazies.clone();
        for p in params {
            self.lazies.remove(p);
        }
        saved
    }

    /// Open the implicit scope of a body's own `using` parameters.
    fn push_implicit_params(&mut self, params: &[String], sig: &[ParamSig], captured: usize) {
        let visible = params.len().saturating_sub(captured);
        let clause = params[..visible]
            .iter()
            .zip(sig)
            .filter(|(_, s)| s.implicit_clause);
        self.implicits
            .nest(clause.filter_map(|(p, s)| Some((p.clone(), s.ty.clone()?))));
    }

    /// The body of a `def`, whose last statement is its result.
    fn result(&mut self, body: &[Stmt]) -> Result<(), String> {
        let harmonized = match self.ret_ty {
            Some(_) => None,
            None => self.harmonized_block(body),
        };
        self.tail(harmonized.as_deref().unwrap_or(body))
    }

    /// Compile a statement list in tail position: every leading statement is a
    /// side effect, and the final one's value becomes the function result. An
    /// `if`/`else` in tail position returns from each branch (so `def f = if (c)
    /// a else b` works, including the canonical recursive `fact`).
    fn tail(&mut self, stmts: &[Stmt]) -> Result<(), String> {
        let Some((last, init)) = stmts.split_last() else {
            self.emit_return_unit(0);
            return Ok(());
        };
        let depth = self.implicits.starts.len();
        for s in init {
            self.stmt(s)?;
        }
        self.tail_stmt(last)?;
        self.implicits.unnest(depth);
        Ok(())
    }

    fn tail_stmt(&mut self, s: &Stmt) -> Result<(), String> {
        let owned;
        let kind = match compound_as_value(s) {
            Some(e) => {
                owned = StmtKind::Expr(e);
                &owned
            }
            None => &s.kind,
        };
        match kind {
            // The value of a tail expression is the function's result — unless
            // it left something in flight (a raise, or a non-local return out of
            // a `try`/lambda inside it), in which case the check drops the
            // garbage value and dispatches instead.
            StmtKind::Expr(e) => {
                let ty = self.ret_ty.as_deref();
                let result = self
                    .converted(e, ty)
                    .unwrap_or_else(|| typed_literal(e, ty));
                self.expr(&result)?;
                self.unwind_check_dropping(1);
                self.emit_ret_conv(s.line);
                self.b.emit(Op::ReturnValue, s.line);
                Ok(())
            }
            // An explicit `return` already lowers to Return/ReturnValue.
            StmtKind::Return(_) => self.stmt(s),
            // `if`/`else` as a tail expression: each branch is itself a tail.
            StmtKind::If { cond, then, els } => {
                self.expr(cond)?;
                let jf = self.b.emit(Op::JumpIfFalse(0), 0);
                self.tail(then)?; // then-branch returns on every path
                let else_start = self.b.current_pos();
                self.b.patch_jump(jf, else_start);
                if els.is_empty() {
                    // No `else` → the false path yields `Unit`.
                    self.emit_return_unit(0);
                } else {
                    self.tail(els)?;
                }
                Ok(())
            }
            // A loop / other statement in tail position has no value: run it for
            // its effect, then return `Unit`.
            _ => {
                self.stmt(s)?;
                self.emit_return_unit(0);
                Ok(())
            }
        }
    }

    /// Everything the width analysis can prove about a new binding, from its
    /// declared type when it has one and from its initializer otherwise — which
    /// is how Scala itself types a bare `val`. A declared type wins: `val n:
    /// Long = 1` is a `Long`, not the `Int` the initializer alone would suggest.
    fn binding_width(&self, ty: Option<&str>, init: Option<&Expr>) -> Width {
        let (num, elem) = match ty {
            Some(t) => (declared_width(t), declared_element_width(t)),
            None => (
                init.map_or(NumTy::Unknown, |e| self.num_ty(e)),
                init.map_or(NumTy::Unknown, |e| self.elem_ty(e)),
            ),
        };
        // The CLASS follows the same rule as the width: the declared type when
        // it names one, the initializer otherwise. Reading it only from the
        // initializer left every annotated binding classless — a `def`'s
        // parameter has no initializer at all, so `def q(sh: Sh[Int]) =
        // xs.map(sh.s)` could not see that `sh` is a `Sh` and the method value
        // had no arity to expand to.
        let declared_cls = ty
            .map(base_type)
            .filter(|t| self.classes.contains_key(t.as_str()));
        Width {
            num,
            elem,
            cls: declared_cls.or_else(|| init.and_then(|e| self.class_of(e))),
            conv: declared_conv(ty),
            narrow: match ty {
                Some(t) => declared_narrow(t),
                None => init.and_then(|e| self.narrow_of(e)),
            },
            ty: match ty {
                Some(t) => Some(normalize_type(t)),
                None => init.and_then(|e| self.static_type_name(e)),
            },
            shape: self.local_shape(ty, init),
        }
    }

    /// The user-declared class of `e`, when it can be recovered. This is what
    /// lets a field or method access on a value be typed: `val b = new Box(…)`
    /// records `Box`, so `b.n` can read `Box`'s declared field width.
    fn class_of(&self, e: &Expr) -> Option<String> {
        self.on_chain(e, |l| &mut l.class, || self.class_named_by(e))
    }

    /// The binding `name` of the literal or block whose body is being analysed,
    /// which shadows one in scope.
    fn analysed_param(&self, name: &str) -> Option<Width> {
        let params = self.body_params.borrow();
        let found = params.iter().rev().find(|(p, _)| p == name);
        found.map(|(_, w)| w.clone())
    }

    fn class_named_by(&self, e: &Expr) -> Option<String> {
        if let Some(t) = self.typed_call_result(e) {
            return Some(base_type(&t)).filter(|t| self.classes.contains_key(t));
        }
        match e {
            Expr::New { name, .. } => self.classes.contains_key(name).then(|| name.clone()),
            // A `case class` is also constructed through its companion `apply`,
            // written without `new`.
            Expr::Call { name, .. } => self
                .classes
                .get(name)
                .filter(|m| m.is_case)
                .map(|_| name.clone()),
            Expr::Var(n) => match self.analysed_param(n) {
                Some(w) => w
                    .shape
                    .map(|t| base_type(&t))
                    .filter(|t| self.classes.contains_key(t)),
                None => self.widths.get(n).and_then(|w| w.cls.clone()),
            },
            Expr::Method {
                recv, name, args, ..
            } => self.member_class(recv, name, args),
            Expr::Binary { op, lhs, rhs } => {
                let name = user_operator_name(*op);
                let member = self.member_class(lhs, name, std::slice::from_ref(rhs));
                member.or_else(|| match self.enriched_operand(*op, lhs, rhs)? {
                    Expr::Call { name, .. } => {
                        let result = base_type(self.func_ret_ty.get(&name)?);
                        self.classes.contains_key(&result).then_some(result)
                    }
                    call => self.class_of(&call),
                })
            }
            _ => None,
        }
    }

    /// The class of the program that the member call `recv.name(args)` answers
    /// an instance of, from the declared type of the method or field.
    fn member_class(&self, recv: &Expr, name: &str, args: &[Expr]) -> Option<String> {
        let singleton = match recv {
            Expr::Var(o) => self.objects.get(o),
            _ => None,
        };
        if let Expr::Var(o) = recv {
            let object = self.companions.get(o).unwrap_or(o);
            let key = method_sub_name(object, name);
            if let Some(t) = self.func_ret_ty.get(&key).map(|t| base_type(t)) {
                if self.objects.contains_key(object) && self.classes.contains_key(&t) {
                    return Some(t);
                }
            }
        }
        let owner = match singleton {
            Some(o) => o.supers.iter().find(|s| self.classes.contains_key(*s))?,
            None => &self.class_of(recv)?,
        };
        let meta = self.classes.get(owner)?;
        meta.result_classes
            .get(name)
            .or_else(|| meta.field_types.get(name).filter(|_| args.is_empty()))
            .filter(|t| self.classes.contains_key(*t))
            .cloned()
    }

    /// The width of the ELEMENTS of a collection-valued expression — the width
    /// Scala reads off `List[Int]` and this frontend has to recover from the
    /// syntax. It types a lambda parameter traversing the collection, and it is
    /// the result width of `sum`/`product`/`max`/`min`.
    fn elem_ty(&self, e: &Expr) -> NumTy {
        match self.elem_ty_of(e) {
            NumTy::Unknown => self
                .shape(e)
                .and_then(|t| self.element(&t))
                .map_or(NumTy::Unknown, |t| declared_width(&t)),
            proven => proven,
        }
    }

    fn elem_ty_of(&self, e: &Expr) -> NumTy {
        match e {
            Expr::Var(n) => match self.analysed_param(n) {
                Some(w) => w.elem,
                None => self.widths.get(n).map_or(NumTy::Unknown, |w| w.elem),
            },
            // A collection literal is typed by its elements: `List(1, 2)` is a
            // `List[Int]`, `List(1L, 2L)` a `List[Long]`, and a mixed or
            // non-integer one answers `Unknown` through `combine`. An EMPTY
            // literal has no element type here (`Nil`, `List()`), which is the
            // conservative answer.
            // A `Char` element makes it a collection of `Char`s, whose `sum` is a
            // `Char` (`CharIsIntegral.plus`), not the `Int` a `Char` widens to
            // in arithmetic — the rule `'a' to 'e'` follows below.
            Expr::Collection { ctor, targs, .. }
                if SEQ_CTORS.contains(&ctor.as_str()) && !targs.is_empty() =>
            {
                declared_width(&targs[0])
            }
            Expr::Collection { ctor, elems, .. } if SEQ_CTORS.contains(&ctor.as_str()) => {
                if elems.iter().any(|x| matches!(x, Expr::Char(_))) {
                    return NumTy::Unknown;
                }
                combine_all(elems.iter().map(|x| self.num_ty(x)))
            }
            Expr::Method {
                recv, name, args, ..
            } => self.method_elem_ty(recv, name, args),
            _ => NumTy::Unknown,
        }
    }

    /// The element width of a collection-valued method result.
    fn method_elem_ty(&self, recv: &Expr, name: &str, args: &[Expr]) -> NumTy {
        // `a to b` / `a until b` — a `Range` of the endpoints' width. Scala's
        // `1 to 3` is a `Range` (an `Int` one); `1L to 3L` is a
        // `NumericRange[Long]`, which does not wrap.
        // A `Char` endpoint makes it a `NumericRange[Char]`, whose elements are
        // `Char`s, not the `Int` a `Char` widens to in arithmetic.
        // `List.range(a, b[, step])` / `Vector.range(…)` / `Seq.range(…)` —
        // elements of the endpoints' width.
        if name == "range"
            && (2..=3).contains(&args.len())
            && matches!(recv, Expr::Var(c) if SEQ_CTORS.contains(&c.as_str()) && self.is_library_name(c))
        {
            return combine_all(args.iter().map(|a| self.num_ty(a)));
        }
        if args.len() == 1 && matches!(name, "to" | "until") {
            if matches!(recv, Expr::Char(_)) || matches!(&args[0], Expr::Char(_)) {
                return NumTy::Unknown;
            }
            return self.num_ty(recv).combine(self.num_ty(&args[0]));
        }
        // The combinators that return a collection of the SAME element type, so
        // `xs.filter(…).sum` is still typed by `xs`. Not `map`: its element type
        // is the width of the lambda BODY, which would have to be analysed with
        // the parameter bound to a width the compiler is not holding yet (see
        // BUGS.md).
        if args.is_empty() && ELEM_PRESERVING_NILADIC.contains(&name)
            || args.len() == 1 && ELEM_PRESERVING_MONADIC.contains(&name)
        {
            return self.elem_ty(recv);
        }
        // `xs.map(x => body)` — the width of the BODY with `x` bound to the
        // receiver's element width; `flatMap`'s body is a collection, so its
        // ELEMENT width. A body this cannot type (a block, a call it cannot
        // see into) answers `Unknown`, as before.
        if let (
            [Expr::Lambda {
                params,
                body,
                partial: false,
            }],
            "map" | "flatMap",
        ) = (args, name)
        {
            if let [p] = params.as_slice() {
                let pw = self.lambda_widths(recv, name, args).pop();
                let pw = pw.unwrap_or_else(|| Width::num(self.elem_ty(recv)));
                self.body_params.borrow_mut().push((p.clone(), pw));
                let r = if name == "map" {
                    self.num_ty(body)
                } else {
                    self.elem_ty(body)
                };
                self.body_params.borrow_mut().pop();
                return r;
            }
        }
        NumTy::Unknown
    }

    /// The statically known numeric width of `e` — see [`NumTy`]. Everything
    /// this cannot prove answers [`NumTy::Unknown`], which suppresses narrowing.
    fn num_ty(&self, e: &Expr) -> NumTy {
        self.on_chain(
            e,
            |l| &mut l.width,
            || match self.num_ty_of(e) {
                NumTy::Unknown => self.shape(e).map_or(NumTy::Unknown, |t| declared_width(&t)),
                proven => proven,
            },
        )
    }

    fn num_ty_of(&self, e: &Expr) -> NumTy {
        match e {
            Expr::Int(_) => NumTy::Int,
            Expr::Long(_) => NumTy::Long,
            Expr::Float32(_) => NumTy::Float32,
            // A `Char` widens to `Int` the moment it enters arithmetic: `'a' + 1`
            // is the `Int` 98, and `Char` itself has no arithmetic of its own.
            Expr::Char(_) => NumTy::Int,
            Expr::Var(n) => {
                let bound = self
                    .body_params
                    .borrow()
                    .iter()
                    .rev()
                    .find(|(p, _)| p == n)
                    .map(|(_, w)| w.num);
                bound.unwrap_or_else(|| self.widths.get(n).map_or(NumTy::Unknown, |w| w.num))
            }
            // `-x` and `~x` keep their operand's width.
            Expr::Unary {
                op: UnOp::Neg | UnOp::Complement,
                rhs,
            } => self.num_ty(rhs),
            Expr::Binary {
                op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod,
                lhs,
                rhs,
            } => self.num_ty(lhs).combine(self.num_ty(rhs)),
            Expr::Method {
                recv, name, args, ..
            } => self.method_width(recv, name, args),
            // A call to a user `def` with a declared return type. This is the
            // only width a call site can know: the body is compiled separately
            // and its result is whatever the annotation promised.
            // A call to a user `def` with a declared return type, OR an indexed
            // read of a collection BINDING — `a(0)` parses as a call on the bare
            // name `a`, and when `a` is a binding rather than a `def` the answer
            // is one of its elements. A `def` of the same name wins, since a
            // call site cannot mean both.
            Expr::Call { name, args, .. } => match self.def_widths.get(name) {
                Some(w) => *w,
                None if args.len() == 1 => self.widths.get(name).map_or(NumTy::Unknown, |w| w.elem),
                None => NumTy::Unknown,
            },
            _ => NumTy::Unknown,
        }
    }

    /// The answer `work` gives for `e`, worked out once per expression `e` is
    /// built from: the receivers, operands, arguments and elements read in the
    /// same scope as `e`. The width, type and class of each ask several
    /// questions of those inside it, so an unmemoized walk multiplies with
    /// every level.
    fn on_chain<T: Clone>(
        &self,
        e: &Expr,
        slot: fn(&mut Link) -> &mut Option<T>,
        work: impl FnOnce() -> T,
    ) -> T {
        if !matches!(
            e,
            Expr::Method { .. }
                | Expr::Binary { .. }
                | Expr::Call { .. }
                | Expr::New { .. }
                | Expr::Collection { .. }
                | Expr::Tuple(_)
        ) {
            return work();
        }
        let key = std::ptr::from_ref(e);
        if let Some(link) = self.links.borrow_mut().get_mut(&key) {
            if let Some(known) = slot(link) {
                return known.clone();
            }
        }
        // The outermost link owns the entries: every link outlives this call,
        // so its address names it for as long as its entry is here.
        let mut owned = Vec::new();
        if !self.links.borrow().contains_key(&key) {
            let mut inside = vec![e];
            while let Some(at) = inside.pop() {
                owned.push(std::ptr::from_ref(at));
                match at {
                    Expr::Method { recv, args, .. } => {
                        inside.push(recv);
                        inside.extend(args);
                    }
                    Expr::Binary { lhs, rhs, .. } => inside.extend([&**lhs, rhs]),
                    Expr::Call { args, .. }
                    | Expr::New { args, .. }
                    | Expr::Collection { elems: args, .. }
                    | Expr::Tuple(args) => inside.extend(args),
                    _ => {}
                }
            }
            let mut links = self.links.borrow_mut();
            links.extend(owned.iter().map(|&l| (l, Link::default())));
        }
        let answer = work();
        let mut links = self.links.borrow_mut();
        if let Some(link) = links.get_mut(&key) {
            *slot(link) = Some(answer.clone());
        }
        for l in &owned {
            links.remove(l);
        }
        answer
    }

    /// Whether `e` is statically a `Byte` or a `Short`: a binding declared at
    /// one, or a `toByte`/`toShort` result. Any arithmetic on one is an `Int`,
    /// so nothing compound qualifies.
    fn narrow_of(&self, e: &Expr) -> Option<crate::host::IntBox> {
        match e {
            Expr::Var(n) => self.widths.get(n).and_then(|w| w.narrow),
            Expr::Method { name, args, .. } if args.is_empty() => match name.as_str() {
                "toByte" => Some(crate::host::IntBox::Byte),
                "toShort" => Some(crate::host::IntBox::Short),
                _ => None,
            },
            _ => None,
        }
    }

    /// The box an integer of statically known type keeps when it is WIDENED to
    /// `Any`: `Long`/`Short`/`Byte` from [`Compiler::int_box`], and `Int` for an
    /// expression proven 32-bit. `None` where the static type is not known —
    /// that value stays a plain integer, which every integral type test accepts.
    fn any_box(&self, e: &Expr) -> Option<crate::host::IntBox> {
        if matches!(e, Expr::Char(_)) {
            return None;
        }
        self.int_box(e)
            .or_else(|| (self.num_ty(e) == NumTy::Int).then_some(crate::host::IntBox::Int))
    }

    /// `e` reaching a position of declared type `to`, rewritten to keep integer
    /// boxes where `to` widens them: `Any` itself (and its aliases), the
    /// elements of a collection literal declared `C[Any]`, and the values of a
    /// `Map` literal declared `Map[K, Any]`. `None` when nothing is widened.
    fn widened(&self, e: &Expr, to: &str) -> Option<Expr> {
        let widen = |x: &Expr| Expr::Call {
            name: crate::parser::ANY_WIDEN.to_string(),
            args: vec![x.clone()],
            line: 0,
        };
        let to = to.trim();
        if is_any_type(to) {
            // A block widens through its last expression.
            let ends_in_expr =
                |s: &[Stmt]| matches!(s.last().map(|x| &x.kind), Some(StmtKind::Expr(_)));
            let block_ending_in_expr = match e {
                Expr::Block(s) if ends_in_expr(s) => Some(s),
                _ => None,
            };
            if let Some(stmts) = block_ending_in_expr {
                let (last, init) = stmts.split_last()?;
                let StmtKind::Expr(result) = &last.kind else {
                    return None;
                };
                let mark = self.body_params.borrow().len();
                for s in init {
                    if let StmtKind::Local { name, ty, init, .. } = &s.kind {
                        let shape = self.local_shape(ty.as_deref(), init.as_ref());
                        let w = self.shape_width(shape);
                        self.body_params.borrow_mut().push((name.clone(), w));
                    }
                }
                let w = self.widened(result, to);
                self.body_params.borrow_mut().truncate(mark);
                let mut out = init.to_vec();
                out.push(Stmt {
                    line: last.line,
                    kind: StmtKind::Expr(w?),
                });
                return Some(Expr::Block(out));
            }
            // A block ending in an `if` STATEMENT widens through both of its
            // branches, which are blocks themselves.
            if let Expr::Block(stmts) = e {
                let (last, init) = stmts.split_last()?;
                let StmtKind::If { cond, then, els } = &last.kind else {
                    return None;
                };
                if els.is_empty() {
                    return None;
                }
                let mark = self.body_params.borrow().len();
                for s in init {
                    if let StmtKind::Local { name, ty, init, .. } = &s.kind {
                        let shape = self.local_shape(ty.as_deref(), init.as_ref());
                        let w = self.shape_width(shape);
                        self.body_params.borrow_mut().push((name.clone(), w));
                    }
                }
                let unblock = |b: Option<Expr>, orig: &Vec<Stmt>| match b {
                    Some(Expr::Block(s)) => (s, true),
                    _ => (orig.clone(), false),
                };
                let (t, tw) = unblock(self.widened(&Expr::Block(then.clone()), to), then);
                let (f, fw) = unblock(self.widened(&Expr::Block(els.clone()), to), els);
                self.body_params.borrow_mut().truncate(mark);
                if !tw && !fw {
                    return None;
                }
                let mut out = init.to_vec();
                out.push(Stmt {
                    line: last.line,
                    kind: StmtKind::If {
                        cond: cond.clone(),
                        then: t,
                        els: f,
                    },
                });
                return Some(Expr::Block(out));
            }
            // The expected type reaches into each branch of an `if`, so each keeps
            // its OWN box: `val v: Any = if (c) 1 else 2L` is an `Integer` or a
            // `Long`, never a harmonized one.
            if let Expr::If {
                cond,
                then,
                els: Some(els),
            } = e
            {
                let (t, f) = (self.widened(then, to), self.widened(els, to));
                if t.is_some() || f.is_some() {
                    return Some(Expr::If {
                        cond: cond.clone(),
                        then: Box::new(t.unwrap_or_else(|| (**then).clone())),
                        els: Some(Box::new(f.unwrap_or_else(|| (**els).clone()))),
                    });
                }
                return None;
            }
            if let Expr::Match { scrut, arms } = e {
                let arms = self.widened_arms(arms, self.shape(scrut).as_deref(), to)?;
                return Some(Expr::Match {
                    scrut: scrut.clone(),
                    arms,
                });
            }
            return self.any_box(e).map(|_| widen(e));
        }
        // `xs.map(x => body)` reaching `C[Any]`: the BODY is what is widened, so
        // each element keeps the box of the branch that made it
        // (`if (even) i else i.toLong` gives `Integer`s and `Long`s).
        if let Expr::Method {
            recv,
            name,
            args,
            line,
        } = e
        {
            if let (
                [Expr::Lambda {
                    params,
                    body,
                    partial: false,
                }],
                "map",
            ) = (args.as_slice(), name.as_str())
            {
                if let ([p], Some((_, targs))) = (params.as_slice(), to.split_once('[')) {
                    let one = split_type_args(targs.strip_suffix(']')?);
                    if matches!(one.as_slice(), [t] if is_any_type(t)) {
                        let pw = Width::num(self.elem_ty(recv));
                        self.body_params.borrow_mut().push((p.clone(), pw));
                        let wb = self.widened(body, "Any");
                        self.body_params.borrow_mut().pop();
                        if let Some(wb) = wb {
                            return Some(Expr::Method {
                                recv: recv.clone(),
                                name: name.clone(),
                                args: vec![Expr::Lambda {
                                    params: params.clone(),
                                    body: Box::new(wb),
                                    partial: false,
                                }],
                                line: *line,
                            });
                        }
                    }
                }
            }
        }
        let Expr::Collection { ctor, elems, .. } = e else {
            // A sequence that is not a literal, reaching `C[Any]`: its elements
            // are boxed at run time when their static width is PROVEN (`val ys:
            // List[Long] = …; val xs: List[Any] = ys`). An unproven element type —
            // a `map` result — is left alone.
            let (_, targs) = to.split_once('[')?;
            let one = split_type_args(targs.strip_suffix(']')?);
            let [t] = one.as_slice() else {
                return None;
            };
            if !is_any_type(t) {
                return None;
            }
            let code = match self.elem_ty(e) {
                NumTy::Int => 'I',
                NumTy::Long => 'J',
                _ => return None,
            };
            return Some(Expr::Call {
                name: crate::parser::ANY_WIDEN_ELEMS.to_string(),
                args: vec![e.clone(), Expr::Int(i64::from(u32::from(code)))],
                line: 0,
            });
        };
        let (base, targs) = to.split_once('[')?;
        let targs = targs.strip_suffix(']')?;
        let parts: Vec<&str> = split_type_args(targs);
        let elems: Vec<Expr> = match (simple_type_name_of(base), parts.as_slice()) {
            ("Map", [_, v]) if is_any_type(v) => elems
                .iter()
                .map(|x| match x {
                    Expr::Tuple(kv) if kv.len() == 2 && self.any_box(&kv[1]).is_some() => {
                        Expr::Tuple(vec![kv[0].clone(), widen(&kv[1])])
                    }
                    other => other.clone(),
                })
                .collect(),
            (_, [t]) if is_any_type(t) => {
                // The literals of `Vector(1, 2L)` are harmonized even where a
                // `Seq[Any]` is expected: its `1` is a `java.lang.Long`.
                let harmonized = self.harmonized_elements(elems);
                let elems = harmonized.as_deref().unwrap_or(elems).iter();
                elems
                    .map(|x| match self.any_box(x) {
                        Some(_) => widen(x),
                        None => x.clone(),
                    })
                    .collect()
            }
            _ => return None,
        };
        Some(Expr::Collection {
            targs: Vec::new(),
            ctor: ctor.clone(),
            elems,
        })
    }

    /// The arms of a `match` on a scrutinee of type `scrut`, each widened to
    /// `to`. `None` when no arm is.
    fn widened_arms(
        &self,
        arms: &[MatchArm],
        scrut: Option<&str>,
        to: &str,
    ) -> Option<Vec<MatchArm>> {
        let widened: Vec<Option<Expr>> = arms
            .iter()
            .map(|arm| {
                let mark = self.body_params.borrow().len();
                self.push_shapes(self.binder_shapes(&arm.pat, scrut));
                let body = self.widened(&Expr::Block(arm.body.clone()), to);
                self.body_params.borrow_mut().truncate(mark);
                body
            })
            .collect();
        if widened.iter().all(Option::is_none) {
            return None;
        }
        let arms = arms.iter().zip(widened).map(|(arm, body)| match body {
            Some(Expr::Block(body)) => MatchArm {
                body,
                ..arm.clone()
            },
            _ => arm.clone(),
        });
        Some(arms.collect())
    }

    /// The boxed integral class a `java.util.Formatter` argument would carry,
    /// where it is not `Integer` and this frontend can prove it.
    fn int_box(&self, e: &Expr) -> Option<crate::host::IntBox> {
        self.narrow_of(e)
            .or_else(|| (self.num_ty(e) == NumTy::Long).then_some(crate::host::IntBox::Long))
    }

    /// The widths a class's own body sees by bare name: every field of the class,
    /// own and inherited. A constructor body and every method body start from
    /// these, because a bare field reference in either resolves to `this.field`.
    fn class_field_widths(&self, cls: &str) -> HashMap<String, Width> {
        let Some(meta) = self.classes.get(cls) else {
            return HashMap::new();
        };
        meta.field_names
            .iter()
            .map(|f| {
                let shape = self
                    .component_type(&self.self_type(cls), f)
                    .or_else(|| self.member_shape(cls, f));
                let typed = self.shape_width(shape);
                let w = match meta.member_widths.get(f) {
                    Some(&w) if w != NumTy::Unknown => w,
                    _ => typed.num,
                };
                let cls = meta
                    .field_types
                    .get(f)
                    .filter(|t| self.classes.contains_key(t.as_str()))
                    .cloned();
                let width = Width {
                    cls,
                    num: w,
                    ..typed
                };
                (f.clone(), width)
            })
            .collect()
    }

    /// The declared width of `cls`'s member `name`, or `None` when `cls` has no
    /// such member — in which case the call is a stdlib one on the instance and
    /// the name-based rules still apply.
    fn member_width(&self, cls: &str, name: &str) -> Option<NumTy> {
        self.classes.get(cls)?.member_widths.get(name).copied()
    }

    /// Whether `e` could evaluate to an instance of a user-declared class.
    ///
    /// Answers `false` only where the receiver is something else for certain — a
    /// literal of a built-in kind, or an expression whose numeric width is
    /// already proven. Everything else is `true`, because a wrong `false` here
    /// would let a stdlib rule outrank a user declaration, which is the bug
    /// `member_width` exists to prevent.
    fn could_be_user_instance(&self, e: &Expr) -> bool {
        match e {
            Expr::Int(_)
            | Expr::Long(_)
            | Expr::Float(_)
            | Expr::Float32(_)
            | Expr::Str(_)
            | Expr::Char(_)
            | Expr::Bool(_)
            | Expr::Collection { .. }
            | Expr::Tuple(_)
            | Expr::Lambda { .. }
            | Expr::Format { .. } => false,
            Expr::Unary { rhs, .. } => self.could_be_user_instance(rhs),
            _ => self.num_ty(e) == NumTy::Unknown,
        }
    }

    /// Whether ANY user-declared class names `name` as a member. A receiver
    /// that could be an instance of that class cannot take a stdlib width.
    fn user_declares_member(&self, name: &str) -> bool {
        self.classes
            .values()
            .any(|m| m.member_widths.contains_key(name))
    }

    /// The width of a method call's result. Split three ways: names that are
    /// always `Int` (lengths, indices, comparisons), names that keep the
    /// receiver's width (`abs`, the shifts), and the operator spellings, which
    /// promote to the wider of the two operands.
    fn method_width(&self, recv: &Expr, name: &str, args: &[Expr]) -> NumTy {
        if args.is_empty() {
            if let Expr::Var(owner) = recv {
                if companion_bound(owner, name).is_some() {
                    return declared_width(owner);
                }
            }
        }
        // `math.abs(n)` / `math.max(a, b)` — the module is a namespace, not a
        // value, so the width comes from the ARGUMENTS. Scala keeps these at the
        // argument's own width (`math.abs(Int.MinValue)` is `Int.MinValue`).
        if math_module(recv).is_some() {
            return match (name, args.len()) {
                ("abs" | "signum", 1) => self.num_ty(&args[0]),
                ("max" | "min", 2) | ("floorDiv" | "floorMod", 2) => {
                    self.num_ty(&args[0]).combine(self.num_ty(&args[1]))
                }
                _ => NumTy::Unknown,
            };
        }
        if let Some(w) = boxed_module(recv).and_then(|m| java_box_member_width(&m, name)) {
            return w;
        }
        if matches!(name, "nanoTime" | "currentTimeMillis")
            && self.system_member(recv, name).is_some()
        {
            return NumTy::Long;
        }
        if name == "toLong" {
            return NumTy::Long;
        }
        // `.toFloat` is Scala's narrowing conversion TO single precision, so its
        // result is a `Float` whatever the receiver was.
        if name == "toFloat" {
            return NumTy::Float32;
        }
        // `Float.MaxValue` / `MinValue` / `MinPositiveValue` / `NaN` / the two
        // infinities, in either the Scala or the `java.lang.Float` spelling.
        // The integer companions are handled by `companion_bound` above, which
        // answers a bound and so cannot name a floating one.
        if args.is_empty() && boxed_module(recv).is_some_and(|m| m == "Float" || m == "java.Float")
        {
            return NumTy::Float32;
        }
        // A member of a singleton `object`, read off its own declaration.
        // `Expr::Var` is the only receiver shape that can name one: an object is
        // reached by its name, never by a value.
        if let Expr::Var(o) = recv {
            if let Some(w) = self
                .objects
                .get(o)
                .and_then(|m| m.member_widths.get(name))
                .copied()
            {
                return w;
            }
        }
        // A member of a USER-DECLARED class is typed by that class's own
        // declaration, and it takes priority over every name-based rule below.
        // Without this, `case class FileRec(name: String, size: Long)` had
        // `f.size` typed `Int` — because `size` is a stdlib `Int` method name —
        // and `f.size * 2` wrapped a `Long` field to 32 bits. The receiver's
        // width is not what was unproven there; the receiver was unproven and a
        // width was claimed anyway, which is the one thing `NumTy::Unknown`
        // exists to prevent.
        if let Some(w) = self
            .class_of(recv)
            .and_then(|cls| self.member_width(&cls, name))
        {
            return w;
        }
        // The same name declared by SOME user class, on a receiver that could BE
        // an instance of it: the call may land there, so no stdlib rule can be
        // claimed. A receiver already known to be a primitive or a collection is
        // exempt — otherwise one `class Thing { def abs: Int }` anywhere in the
        // program would stop `(-2147483648).abs` from wrapping.
        // The name test comes first on purpose: it is a hash lookup per class and
        // does not depend on the receiver, while the receiver test walks an
        // expression. Most programs declare no member named like a stdlib one, so
        // this short-circuits before anything is walked.
        if self.user_declares_member(name) && self.could_be_user_instance(recv) {
            return NumTy::Unknown;
        }
        // `xs.sum` / `xs.product` — the ELEMENT type, which is the width Scala
        // reads off `List[Int]` and the reason `(1 to 100000).sum` answers
        // 705082704 rather than 5000050000. `max`/`min` are the same rule; they
        // cannot overflow, so they type an enclosing expression without being
        // narrowed themselves.
        if args.is_empty() && ELEM_RESULT_METHODS.contains(&name) {
            return self.elem_ty(recv);
        }
        // `a(i)` — an indexed read answers one ELEMENT, so it takes the
        // receiver's element width. A receiver with no element type (a `Map`, a
        // function value, an unproven binding) answers `Unknown` and nothing is
        // claimed.
        if args.len() == 1 && name == "apply" {
            return self.elem_ty(recv);
        }
        if INT_RESULT_METHODS.contains(&name) {
            return NumTy::Int;
        }
        if WIDTH_PRESERVING_METHODS.contains(&name) {
            return self.num_ty(recv);
        }
        if args.len() == 1 && WIDTH_COMBINING_METHODS.contains(&name) {
            return self.num_ty(recv).combine(self.num_ty(&args[0]));
        }
        NumTy::Unknown
    }

    /// Return `Unit` from the current frame.
    ///
    /// `Unit` and `null` are different values that print differently — `()` and
    /// `null` — so they cannot share fusevm's `Undef`, which is what a bare
    /// `Op::Return` leaves behind. That is why `println(f())` on a `Unit`-valued
    /// `f` used to render `null`. The unit LITERAL already lowers to an empty
    /// tuple, and it is structural (`() == ()` holds, `toString` is `()`), so
    /// returning the same value makes every `Unit` in the language one thing
    /// rather than adding a second representation.
    /// Convert the value about to be returned to the declared return type,
    /// when the body declares a floating one (see [`Self::ret_conv`]).
    fn emit_ret_conv(&mut self, line: u32) {
        if let Some(c) = self.ret_conv.clone() {
            self.emit_conv(&c, line);
        }
    }

    /// Apply a declared-type conversion to the value on top of the stack.
    fn emit_conv(&mut self, conv: &Conv, line: u32) {
        match conv {
            Conv::Width(id) => {
                self.b.emit(Op::CallBuiltin(*id, 1), line);
            }
            Conv::Shape(ty) => {
                let c = self.b.add_constant(Value::str(ty.clone()));
                self.b.emit(Op::LoadConst(c), line);
                self.b
                    .emit(Op::CallBuiltin(crate::host::SCONV_SHAPE, 2), line);
            }
            Conv::Unit => {
                self.b.emit(Op::Pop, line);
                self.emit_unit(line);
            }
        }
    }

    fn emit_return_unit(&mut self, line: u32) {
        self.emit_unit(line);
        self.b.emit(Op::ReturnValue, line);
    }

    /// Push the `Unit` value. Kept distinct from `Op::LoadUndef`, which stays
    /// the representation of `null` and of a genuinely absent value.
    fn emit_unit(&mut self, line: u32) {
        self.b
            .emit(Op::CallBuiltin(crate::host::MAKE_TUPLE, 0), line);
    }

    /// Wrap the integer on top of the stack back to 32 bits — Scala's `Int`
    /// overflow. `(n << 32) >> 32` sign-extends the low half, so 2147483648
    /// becomes -2147483648, which is what `2147483647 + 1` answers.
    ///
    /// Emitted as a shift pair rather than a host builtin on purpose: fusevm's
    /// JIT and AOT tiers compile `Shl`/`Shr` (to `ishl`/`sshr`) but REFUSE to
    /// trace through `CallBuiltin`, so a builtin here would silently stop every
    /// arithmetic loop in the program from ever being compiled. This is the same
    /// recipe the Java frontend uses for the identical rule.
    fn emit_wrap32(&mut self, line: u32) {
        self.b.emit(Op::LoadInt(32), line);
        self.b.emit(Op::Shl, line);
        self.b.emit(Op::LoadInt(32), line);
        self.b.emit(Op::Shr, line);
    }

    /// Wrap only when the result is provably a 32-bit `Int`. A `Long` result
    /// must keep its full width, a `Float` is not an integer at all, and an
    /// unproven one might be a `Double` or a `String`, which the shift pair
    /// would destroy — so all three are left alone.
    fn narrow(&mut self, w: NumTy, line: u32) {
        if w == NumTy::Int {
            self.emit_wrap32(line);
        }
    }

    /// Emit one arithmetic operation at 32-bit `Float` width, with both operands
    /// already on the stack.
    ///
    /// A comparison never reaches here: the caller gates on the result type
    /// being [`NumTy::Float32`], which only the five arithmetic operators
    /// produce. `::` cannot either — its result is a `List`.
    fn emit_f32_arith(&mut self, op: BinOp, line: u32) {
        let code = match op {
            BinOp::Sub => crate::host::f32_op::SUB,
            BinOp::Mul => crate::host::f32_op::MUL,
            BinOp::Div => crate::host::f32_op::DIV,
            BinOp::Mod => crate::host::f32_op::REM,
            _ => crate::host::f32_op::ADD,
        };
        self.b.emit(Op::LoadInt(code), line);
        self.b
            .emit(Op::CallBuiltin(crate::host::SF32_ARITH, 3), line);
    }

    /// Round every parameter declared `Float` to single precision on entry, in
    /// the slots the prologue just filled. `base` is the slot the first
    /// parameter landed in — 0 for a `def`, a constructor and an `object`
    /// method, 1 for a class method, whose slot 0 is `this`.
    ///
    /// Scala widens an argument to the declared parameter type, and the `Float`
    /// half of that widening is a rounding: `def f(x: Float)` called `f(1)`
    /// binds `1.0f`, so `println(f(1))` is `1.0` and not `1`. Doing it in the
    /// callee's prologue rather than at the call site covers every call shape —
    /// named arguments, defaults, a call through a method-dispatch chain —
    /// without any of them having to know.
    ///
    /// A by-name parameter is skipped: its slot holds a thunk, not a number, and
    /// each use forces it separately.
    fn emit_f32_params(&mut self, sig: &[ParamSig], base: u16) {
        for (i, s) in sig.iter().enumerate() {
            if s.by_name {
                continue;
            }
            self.emit_f32_param(s.ty.as_deref(), base + i as u16);
        }
    }

    /// The same, for a primary constructor, whose parameter types are carried as
    /// a bare list rather than as [`ParamSig`]s. A constructor parameter is a
    /// field, so this is also what makes `class Q(var w: Float)` hold a `Float`.
    fn emit_f32_param_tys(&mut self, tys: &[Option<String>], base: u16) {
        for (i, t) in tys.iter().enumerate() {
            self.emit_f32_param(t.as_deref(), base + i as u16);
        }
    }

    /// Convert the value in `slot` to the width `ty` declares — narrowing to
    /// `Float`, or widening a `Float` to `Double`. Emitted for no other type.
    ///
    /// Both directions are real conversions, because `Float` and `Double` are
    /// distinct runtime values: `def f(x: Float)` called `f(1)` binds `1.0f`,
    /// and `def g(d: Double)` called `g(0.1f)` binds `0.10000000149011612`. The
    /// callee cannot know which width the caller had, so the prologue converts
    /// unconditionally and each builtin passes through what it does not apply
    /// to.
    fn emit_f32_param(&mut self, ty: Option<&str>, slot: u16) {
        let Some(conv) = declared_conv(ty) else {
            return;
        };
        self.b.emit(Op::GetSlot(slot), 0);
        self.emit_conv(&conv, 0);
        self.b.emit(Op::SetSlot(slot), 0);
    }

    /// Render the value on top of the stack through `Float.toString`, when its
    /// static type says it is a `Float`. A no-op for every other type.
    ///
    /// A `Float` and the `Double` holding its bits print differently — `0.1f` is
    /// `0.1` and the `Double` is `0.10000000149011612` — and the value model
    /// cannot tell them apart, so this is emitted at every point a
    /// statically-`Float` value crosses into a `String`.
    fn emit_f32_str(&mut self, w: NumTy, line: u32) {
        if w == NumTy::Float32 {
            self.b.emit(Op::CallBuiltin(crate::host::SF32_STR, 1), line);
        }
    }

    /// One operand of a [`crate::host::STR_CONCAT`] chain, as the
    /// (value, spec, box) triple it takes: an `f` splice keeps its format spec
    /// and static integral type for the final rendering; any other operand has
    /// neither. A `Float` is rendered here, where its static width is known —
    /// a number's text cannot depend on the operands after it.
    fn concat_operand(&mut self, leaf: &Expr) -> Result<(), String> {
        if let Expr::Format { value, spec, line } = leaf {
            self.expr(value)?;
            if spec.ends_with('s') {
                self.emit_f32_str(self.num_ty(value), *line);
            }
            let c = self.b.add_constant(Value::str(spec.clone()));
            self.b.emit(Op::LoadConst(c), *line);
            match self.int_box(value) {
                Some(bx) => {
                    let k = self.b.add_constant(Value::str(bx.code().to_string()));
                    self.b.emit(Op::LoadConst(k), *line);
                }
                None => {
                    self.b.emit(Op::LoadUndef, *line);
                }
            }
            return Ok(());
        }
        self.expr(leaf)?;
        self.emit_f32_str(self.num_ty(leaf), 0);
        self.b.emit(Op::LoadUndef, 0);
        self.b.emit(Op::LoadUndef, 0);
        Ok(())
    }

    fn binary(&mut self, op: BinOp, lhs: &Expr, rhs: &Expr) -> Result<(), String> {
        // A literal `null` has type `Null`, which has no `+`: Scala 3 rejects
        // `null + "a"` at compile time. (A `String` VALUE holding null does
        // concatenate, which the runtime `+` answers — only the literal is
        // statically known to be `Null`.)
        if op == BinOp::Add && matches!(lhs, Expr::Null) {
            let shown = match rhs {
                Expr::Str(s) => s.clone(),
                _ => "…".to_string(),
            };
            return Err(format!(
                "scalars: `+` is not defined between `null` and `{shown}`"
            ));
        }
        // A concatenation chain one of whose later operands may have an effect
        // computes every operand before rendering any (see
        // [`crate::host::STR_CONCAT`]).
        if op == BinOp::Add {
            if let Some(leaves) = deferred_concat(lhs, rhs) {
                for leaf in &leaves {
                    self.concat_operand(leaf)?;
                }
                let argc = u8::try_from(leaves.len() * 3).expect("bounded by deferred_concat");
                self.b
                    .emit(Op::CallBuiltin(crate::host::STR_CONCAT, argc), 0);
                return Ok(());
            }
        }
        if self.user_short_circuit(op, lhs, rhs)? {
            return Ok(());
        }
        // `&&` / `||` short-circuit: keep the deciding operand as the result.
        match op {
            BinOp::And => {
                self.expr(lhs)?;
                let jf = self.b.emit(Op::JumpIfFalseKeep(0), 0);
                self.b.emit(Op::Pop, 0);
                self.expr(rhs)?;
                let end = self.b.current_pos();
                self.b.patch_jump(jf, end);
                return Ok(());
            }
            BinOp::Or => {
                self.expr(lhs)?;
                let jt = self.b.emit(Op::JumpIfTrueKeep(0), 0);
                self.b.emit(Op::Pop, 0);
                self.expr(rhs)?;
                let end = self.b.current_pos();
                self.b.patch_jump(jt, end);
                return Ok(());
            }
            _ => {}
        }
        if let Some(e) = self.enriched_operand(op, lhs, rhs) {
            return self.expr(&e);
        }
        if let Some(e) = self.extension_operator(op, lhs, rhs) {
            return self.expr(&e);
        }
        if self.user_operator(op, lhs, rhs)? {
            return Ok(());
        }
        // `a < b` on a class that extends `Ordered` is that class's `compare`,
        // not a numeric comparison. Emitted before the operand code below
        // because the chain needs the receiver in a temporary.
        if matches!(op, BinOp::Lt | BinOp::Gt | BinOp::Le | BinOp::Ge)
            && self.ordered_relational(op, lhs, rhs)?
        {
            return Ok(());
        }
        // The result's width, decided before anything is emitted. `Int` operands
        // make an `Int` result, which wraps at 32 bits; a `Long` anywhere in the
        // expression promotes it and suppresses the wrap.
        // A comparison answers `Boolean` and `::` a `List`; neither narrows.
        let w = if matches!(
            op,
            BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod
        ) {
            self.num_ty(lhs).combine(self.num_ty(rhs))
        } else {
            NumTy::Unknown
        };
        // A `Float` operation is performed at 32-bit width THROUGHOUT, not
        // computed at 64 and narrowed after: the double rounding can land a ulp
        // away from the single one Scala performs. So it leaves the native ops
        // entirely — see [`crate::host::SF32_ARITH`]. A `String` concatenation
        // is not arithmetic and never reaches here (`w` is `Unknown` for one),
        // and neither is a comparison.
        if w == NumTy::Float32 {
            self.expr(lhs)?;
            self.expr(rhs)?;
            self.emit_f32_arith(op, 0);
            return Ok(());
        }
        // `"" + f` and `s"$f"` must render `f` as a `Float`, not as the `Double`
        // holding its bits. Only a `+` whose FAR side is a `String` is a
        // concatenation, so that is what gates the conversion; an arithmetic `+`
        // `#::` — the tail is BY-NAME, so it becomes a zero-argument thunk
        // instead of being evaluated here. That is the whole difference from
        // `::`, and it is what lets a `LazyList` be defined in terms of itself:
        // by the time the thunk runs, the binding it reads has been assigned.
        if let BinOp::LazyCons = op {
            self.expr(lhs)?;
            self.lambda(&[], rhs, false)?;
            self.b.emit(Op::CallBuiltin(crate::host::LAZY_CONS, 2), 0);
            return Ok(());
        }
        // `==` on an explicitly ordered `TreeSet`/`TreeMap` compares keys by the
        // ordering's `equiv` (`RB.keysEqual`), which runs user code.
        if (self.has_user_equals || self.may_be_collection(lhs))
            && matches!(op, BinOp::Eq | BinOp::Ne)
        {
            self.expr(lhs)?;
            self.expr(rhs)?;
            let id = if op == BinOp::Eq {
                crate::host::SEQ_VM
            } else {
                crate::host::SNE_VM
            };
            self.b.emit(Op::CallBuiltin(id, 2), 0);
            return Ok(());
        }
        // took the branch above and never reaches here.
        self.expr(lhs)?;
        if op == BinOp::Add && yields_strings(rhs) {
            self.emit_f32_str(self.num_ty(lhs), 0);
        }
        self.expr(rhs)?;
        if op == BinOp::Add && yields_strings(lhs) {
            self.emit_f32_str(self.num_ty(rhs), 0);
        }
        // `"s" + p` renders `p` through its `toString`, and so does `s"$p"` —
        // the parser desugars an interpolation to exactly this, `"" + p + ""`.
        // Both reach fusevm's `Op::Add`, whose numeric hook is a plain
        // `Fn(NumOp, &Value, &Value)` and cannot re-enter the VM to run a user
        // override. Route the whole `+` through the `SADD` builtin instead,
        // which does hold the VM and otherwise answers exactly what the hook
        // does.
        //
        // Gated on the program declaring an override at all, so a program
        // without one emits the `Op::Add` it always did — the JIT-visible
        // arithmetic path is untouched. Whether the OTHER side is the `String`
        // that makes this a concatenation is left to run time: it is a `val`,
        // a parameter or an element at least as often as it is a literal, and
        // a syntactic test misses every one of those.
        // A `+`/`-` on an immutable `Set`/`Map` compares the element or key it
        // adds or removes with the program's `equals` override, which the hook
        // cannot run either.
        // A `+`/`-` whose receiver may be a collection is that collection's
        // MEMBER, and one held under an explicit `Ordering.by(f)` runs `f` to
        // place or find the operand — user code the hook cannot run either.
        if op == BinOp::Sub && (self.may_be_keyed(lhs) || self.may_be_collection(lhs)) {
            self.b.emit(Op::CallBuiltin(crate::host::SSUB_VM, 2), 0);
            self.narrow(w, 0);
            return Ok(());
        }
        if op == BinOp::Add
            && (self.needs_render(lhs)
                || self.needs_render(rhs)
                || self.may_be_keyed(lhs)
                || self.may_be_collection(lhs))
        {
            self.b.emit(Op::CallBuiltin(crate::host::SADD, 2), 0);
            self.narrow(w, 0);
            return Ok(());
        }
        // Scala `/` truncates for two `Int`s; fusevm's native `Op::Div` always
        // floats, so route division through the type-dispatching host builtin.
        if let BinOp::Div = op {
            self.b.emit(Op::CallBuiltin(crate::host::SDIV, 2), 0);
            // `Int.MinValue / -1` overflows to itself — the one division that
            // does not fit back into 32 bits.
            self.narrow(w, 0);
            return Ok(());
        }
        // Scala `%` traps on an integer zero divisor the same way `/` does;
        // fusevm's native `Op::Mod` answers `0` instead, so route it through the
        // host builtin as well.
        if let BinOp::Mod = op {
            self.b.emit(Op::CallBuiltin(crate::host::SMOD, 2), 0);
            self.narrow(w, 0);
            return Ok(());
        }
        // `::` (cons) prepends the left operand to the right `List` via the host
        // constructor builtin.
        if let BinOp::Cons = op {
            self.b.emit(Op::CallBuiltin(crate::host::LIST_CONS, 2), 0);
            return Ok(());
        }
        let vop = match op {
            BinOp::Add => Op::Add,
            BinOp::Sub => Op::Sub,
            BinOp::Mul => Op::Mul,
            BinOp::Div => unreachable!("division routed through the SDIV builtin above"),
            BinOp::Cons => unreachable!("cons routed through the LIST_CONS builtin above"),
            BinOp::LazyCons => unreachable!("`#::` routed through the LAZY_CONS builtin above"),
            BinOp::Mod => unreachable!("remainder routed through the SMOD builtin above"),
            BinOp::Eq => Op::NumEq,
            BinOp::Ne => Op::NumNe,
            BinOp::Lt => Op::NumLt,
            BinOp::Gt => Op::NumGt,
            BinOp::Le => Op::NumLe,
            BinOp::Ge => Op::NumGe,
            BinOp::And | BinOp::Or => unreachable!("handled above"),
        };
        self.b.emit(vop, 0);
        self.narrow(w, 0);
        Ok(())
    }

    /// Push one operand of a `+`, pre-rendering it through `SFORMAT` when the
    /// concatenation would otherwise stringify it behind the VM's back.
    ///
    /// `other` is the operand on the far side: only a `+` with a `String` on one
    /// side is a concatenation, and only the side that is NOT already a `String`
    /// needs converting. A literal, and anything the width analysis has already
    /// proved to be an `Int` or a `Long`, are skipped too — neither can be a
    /// class instance, and wrapping them would put a builtin call in every
    /// `s"…$i…"` of a program that happens to define one override somewhere.
    /// Whether an operand of a `+` could be a class instance whose `toString`
    /// the program overrides — the test that selects [`crate::host::SADD`] over
    /// `Op::Add`.
    ///
    /// A literal, and anything the width analysis has already proved to be an
    /// `Int` or a `Long`, are excluded: neither can be a class instance, so a
    /// program that happens to define one override somewhere keeps the native
    /// `Op::Add` for its arithmetic. So is anything already a `String`, which
    /// renders as itself.
    /// Whether the left operand of a `+`/`-` could be an immutable `Set`/`Map`
    /// in a program that overrides `equals` — the test that selects
    /// [`crate::host::SADD`] / [`crate::host::SSUB_VM`] over the native op. The
    /// same exclusions as [`Self::needs_render`] keep proven arithmetic native.
    fn may_be_keyed(&self, e: &Expr) -> bool {
        self.has_user_equals
            && !yields_strings(e)
            && self.num_ty(e) == NumTy::Unknown
            && !matches!(
                e,
                Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Char(_) | Expr::Bool(_)
            )
    }

    /// Whether the receiver of a `+`/`-` may statically be a collection — the
    /// test that selects [`crate::host::SADD`] / [`crate::host::SSUB_VM`],
    /// which hold the VM, over the native op. A collection's `+`/`-` is a
    /// member, and under an explicit function-keyed ordering it runs user code.
    ///
    /// Decided by the receiver's static type: false once it is proved a value
    /// type (`Int`/`Long`/`Float` by the width analysis, `String`, `Double`,
    /// `Char`, `Boolean`, the big numbers) or a program class, true for a
    /// collection type and for a type this frontend cannot name. A `+`/`-`
    /// keeps its receiver's kind — a collection's answers a collection, a
    /// number's or a `String`'s does not — so a chain is decided by its head:
    /// `ts + "a" + "b"` is two members, `"n=" + k + 1` two concatenations.
    ///
    /// Only in a program that builds an explicitly ordered collection: nothing
    /// else gives a `+`/`-` user code to run (see `has_explicit_ordering`).
    fn may_be_collection(&self, e: &Expr) -> bool {
        if !self.has_explicit_ordering {
            return false;
        }
        const VALUE_TYPES: &[&str] = &[
            "String",
            "java.lang.String",
            "Int",
            "Long",
            "Short",
            "Byte",
            "Double",
            "Float",
            "Char",
            "Boolean",
            "Unit",
            "BigInt",
            "BigDecimal",
        ];
        match e {
            Expr::Binary {
                op: BinOp::Add | BinOp::Sub,
                lhs,
                ..
            } => self.may_be_collection(lhs),
            Expr::Int(_)
            | Expr::Long(_)
            | Expr::Float(_)
            | Expr::Float32(_)
            | Expr::Char(_)
            | Expr::Bool(_)
            | Expr::Str(_)
            | Expr::Null => false,
            _ if self.num_ty(e) != NumTy::Unknown => false,
            _ => match self.static_type_name(e) {
                None => true,
                Some(t) => {
                    let t = base_type(&normalize_type(&t));
                    !VALUE_TYPES.contains(&t.as_str()) && !self.classes.contains_key(t.as_str())
                }
            },
        }
    }

    fn needs_render(&self, e: &Expr) -> bool {
        self.has_user_tostring
            && !yields_strings(e)
            && self.num_ty(e) == NumTy::Unknown
            && !matches!(
                e,
                Expr::Int(_) | Expr::Long(_) | Expr::Float(_) | Expr::Char(_) | Expr::Bool(_)
            )
    }
}

/// The static type of a `java.util` sorted view whose member names only the
/// JDK's navigable collections declare: `headSet(e)`/`tailSet(e)`/
/// `subSet(a, b)` answer a `java.util.SortedSet`, and `headMap(k)`/
/// `tailMap(k)`/`subMap(a, b)` a `java.util.SortedMap` — not the
/// `NavigableSet`/`NavigableMap` the inclusive-flag forms answer.
fn sorted_view_type(e: &Expr) -> Option<&'static str> {
    let Expr::Method { name, args, .. } = e else {
        return None;
    };
    match (name.as_str(), args.len()) {
        ("headSet" | "tailSet", 1) | ("subSet", 2) => Some("java.util.SortedSet"),
        ("headMap" | "tailMap", 1) | ("subMap", 2) => Some("java.util.SortedMap"),
        _ => None,
    }
}

impl Compiler {
    /// The error scalac reports for a member a `java.util.SortedSet`/
    /// `SortedMap` receiver does not have: the inclusive-flag sub-view forms
    /// and the navigation members are `NavigableSet`/`NavigableMap`'s.
    fn sorted_view_rejection(
        &self,
        recv: &Expr,
        name: &str,
        argc: usize,
        line: u32,
    ) -> Option<String> {
        let ty = self.static_type_name(recv)?;
        let ty = base_type(&normalize_type(&ty));
        let missing = match ty.as_str() {
            "java.util.SortedSet" => matches!(
                (name, argc),
                ("headSet" | "tailSet", 2)
                    | ("subSet", 4)
                    | (
                        "floor"
                            | "ceiling"
                            | "higher"
                            | "lower"
                            | "pollFirst"
                            | "pollLast"
                            | "descendingSet"
                            | "descendingIterator",
                        _
                    )
            ),
            "java.util.SortedMap" => matches!(
                (name, argc),
                ("headMap" | "tailMap", 2)
                    | ("subMap", 4)
                    | (
                        "floorKey"
                            | "ceilingKey"
                            | "higherKey"
                            | "lowerKey"
                            | "floorEntry"
                            | "ceilingEntry"
                            | "higherEntry"
                            | "lowerEntry"
                            | "firstEntry"
                            | "lastEntry"
                            | "pollFirstEntry"
                            | "pollLastEntry"
                            | "descendingMap"
                            | "navigableKeySet"
                            | "descendingKeySet",
                        _
                    )
            ),
            _ => false,
        };
        missing.then(|| {
            format!("scalars: {name} with {argc} argument(s) is not a member of {ty} (line {line})")
        })
    }
}

/// The standard library's own instance for an implicit of type `Ordering[T]`
/// that no given in the program supplies: the natural ordering (`Ordering.Int`
/// stands for it here, as for `Ordering[T]` written out; it compares any two
/// values the way `sorted` does). Scala finds it in `Ordering`'s companion,
/// which is in the implicit scope of every `Ordering[T]`.
fn library_instance(ty: &str) -> Option<Expr> {
    if let Some(e) = numeric_instance(ty) {
        return Some(e);
    }
    let ty = ty.trim();
    let ty = ty
        .strip_prefix("scala.math.")
        .or_else(|| ty.strip_prefix("math."))
        .unwrap_or(ty);
    ty.starts_with("Ordering[").then(|| Expr::Method {
        recv: Box::new(Expr::Var("Ordering".to_string())),
        name: "Int".to_string(),
        args: Vec::new(),
        line: 0,
    })
}

/// The standard library's implicit `Numeric[T]` / `Integral[T]` /
/// `Fractional[T]` for a numeric `T` (`Numeric.IntIsIntegral`,
/// `Numeric.DoubleIsFractional`, …): `Integral` only for the integral types,
/// `Fractional` only for `Double`/`Float`/`BigDecimal`, as in the library.
fn numeric_instance(ty: &str) -> Option<Expr> {
    let ty = normalize_type(ty);
    let ty = ty
        .strip_prefix("scala.math.")
        .or_else(|| ty.strip_prefix("math."))
        .unwrap_or(&ty);
    let (class, arg) = ty.split_once('[')?;
    let arg = arg.strip_suffix(']')?;
    let arg = arg
        .strip_prefix("scala.math.")
        .or_else(|| arg.strip_prefix("scala."))
        .unwrap_or(arg);
    let integral = matches!(arg, "Int" | "Long" | "Short" | "Byte" | "Char" | "BigInt");
    let fractional = matches!(arg, "Double" | "Float" | "BigDecimal");
    let fits = match class {
        "Numeric" => integral || fractional,
        "Integral" => integral,
        "Fractional" => fractional,
        _ => false,
    };
    fits.then(|| Expr::Call {
        name: crate::parser::NUMERIC_INSTANCE.to_string(),
        args: vec![Expr::Str(class.to_string()), Expr::Str(arg.to_string())],
        line: 0,
    })
}

/// `StringContext(parts…).f(args…)` as the `f` interpolator expands it: each
/// argument formatted by the conversion that opens the part after it (`%s`
/// when there is none), the parts' escapes decoded and `%%` / `%n` literal. A
/// conversion anywhere else, or an argument count that does not fit the parts,
/// is the compile error Scala reports.
fn string_context_f(parts: &[String], args: &[Expr], line: u32) -> Result<Expr, String> {
    if args.len() + 1 != parts.len() {
        let which = if args.len() + 1 > parts.len() {
            "many"
        } else {
            "few"
        };
        return Err(format!(
            "scalars: too {which} arguments for interpolated string (line {line})"
        ));
    }
    // A literal part: escapes decoded, `%%` and `%n` resolved, any other `%`
    // rejected.
    let literal = |p: &str| -> Result<String, String> {
        let p = crate::host::process_escapes(p)?;
        let mut out = String::new();
        let mut cs = p.chars().peekable();
        while let Some(c) = cs.next() {
            if c != '%' {
                out.push(c);
                continue;
            }
            match cs.next() {
                Some('%') => out.push('%'),
                Some('n') => out.push('\n'),
                _ => {
                    return Err(format!(
                        "scalars: conversions must follow a splice; use %% for literal %, %n for newline (line {line})"
                    ))
                }
            }
        }
        Ok(out)
    };
    let mut e = Expr::Str(literal(&parts[0])?);
    for (arg, part) in args.iter().zip(&parts[1..]) {
        let (spec, rest) = match part.strip_prefix('%') {
            Some(after) if !after.starts_with(['%', 'n']) => {
                let end = after
                    .find(|c: char| c.is_ascii_alphabetic())
                    .map_or(after.len(), |i| i + 1);
                (format!("%{}", &after[..end]), &after[end..])
            }
            _ => ("%s".to_string(), part.as_str()),
        };
        let formatted = Expr::Format {
            value: Box::new(arg.clone()),
            spec,
            line,
        };
        e = Expr::Binary {
            op: BinOp::Add,
            lhs: Box::new(e),
            rhs: Box::new(formatted),
        };
        e = Expr::Binary {
            op: BinOp::Add,
            lhs: Box::new(e),
            rhs: Box::new(Expr::Str(literal(rest)?)),
        };
    }
    Ok(e)
}

/// The members of a `Numeric`/`Integral`/`Fractional` value and their arity,
/// for eta-expanding one used as a function value (`xs.foldLeft(n.zero)(n.plus)`).
fn numeric_member_arity(name: &str) -> Option<usize> {
    Some(match name {
        "plus" | "minus" | "times" | "quot" | "rem" | "div" | "compare" | "lt" | "lteq" | "gt"
        | "gteq" | "equiv" | "max" | "min" => 2,
        "negate" | "abs" | "sign" | "signum" | "toInt" | "toLong" | "toDouble" | "toFloat"
        | "fromInt" | "parseString" => 1,
        _ => return None,
    })
}

/// The `scala.Option` companion members, as the expressions they are:
/// `Option.empty` is `None`, `Option.when(c)(v)` is `if (c) Some(v) else None`
/// and `Option.unless(c)(v)` its converse.
fn option_companion(recv: &Expr, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
    if !matches!(recv, Expr::Var(o) if o == "Option") {
        return None;
    }
    let none = || Expr::Var("None".to_string());
    let some = |v: &Expr| Expr::Call {
        name: "Some".to_string(),
        args: vec![v.clone()],
        line,
    };
    // `when`/`unless` take the value BY NAME: it is evaluated only on the
    // branch that builds the `Some`, which the `if` reproduces.
    let branch = |c: &Expr, then: Expr, els: Expr| Expr::If {
        cond: Box::new(c.clone()),
        then: Box::new(then),
        els: Some(Box::new(els)),
    };
    Some(match (name, args) {
        ("empty", []) => none(),
        ("when", [c, v]) => branch(c, some(v), none()),
        ("unless", [c, v]) => branch(c, none(), some(v)),
        _ => return None,
    })
}

/// The position of the BY-NAME parameter of a library method, by name and
/// argument count: `Option`/`Either`/`Try`.getOrElse(default) and
/// `.orElse(alternative)`, `Map.getOrElse(key, default)` and
/// `mutable.Map.getOrElseUpdate(key, op)`. The argument there is evaluated only
/// when the method needs it, which a side effect or a recursive memo observes.
fn library_by_name_arg(name: &str, argc: usize) -> Option<usize> {
    match (name, argc) {
        ("getOrElse" | "orElse", 1) => Some(0),
        ("getOrElse" | "getOrElseUpdate", 2) => Some(1),
        _ => None,
    }
}

// ── whole-program feature scans ────────────────────────────────────────────
//
// Three compile-time decisions are made once per program from the same walk of
// the AST, so a program that uses none of the three features emits exactly the
// bytecode it did before the feature existed:
//
//   * a `rust { … }` FFI block anywhere arms the `__rust_compile` prologue,
//   * a `try` anywhere arms the per-statement unwind checks, and
//   * a mutable-collection literal anywhere arms the `+=` growable test.

/// The names `e` passes by reference (`$ref(n)` markers), in order.
fn ref_captures_in(e: &Expr) -> Vec<String> {
    let found = std::cell::RefCell::new(Vec::new());
    expr_any(e, &|x| {
        if let Expr::Collection { ctor, elems, .. } = x {
            if let (true, [Expr::Var(n)]) = (ctor == REF_CAPTURE, elems.as_slice()) {
                found.borrow_mut().push(n.clone());
            }
        }
        false
    });
    found.into_inner()
}

/// Whether any expression in `body` (recursively) satisfies `pred`.
fn body_any(body: &[Stmt], pred: &impl Fn(&Expr) -> bool) -> bool {
    body.iter().any(|s| match &s.kind {
        StmtKind::Local { init, .. } => init.as_ref().is_some_and(|e| expr_any(e, pred)),
        StmtKind::Destructure { init, .. } => expr_any(init, pred),
        StmtKind::Assign { value, .. } => expr_any(value, pred),
        StmtKind::PlaceAssign { place, value, .. } => {
            expr_any(place, pred) || expr_any(value, pred)
        }
        StmtKind::Expr(e) => expr_any(e, pred),
        StmtKind::If { cond, then, els } => {
            expr_any(cond, pred) || body_any(then, pred) || body_any(els, pred)
        }
        StmtKind::While { cond, body } => expr_any(cond, pred) || body_any(body, pred),
        StmtKind::Return(e) => e.as_ref().is_some_and(|e| expr_any(e, pred)),
        // Lifted into `Program::functions` before compiling, and scanned there.
        StmtKind::DefDecl(_) | StmtKind::TypeDecl(_) => false,
    })
}

/// Whether `e` or any expression under it satisfies `pred`.
fn expr_any(e: &Expr, pred: &impl Fn(&Expr) -> bool) -> bool {
    if pred(e) {
        return true;
    }
    match e {
        Expr::NamedArg { value, .. } => expr_any(value, pred),
        Expr::Try {
            body,
            catches,
            finalizer,
        } => {
            body_any(body, pred)
                || catches.iter().any(|a| body_any(&a.body, pred))
                || finalizer.as_deref().is_some_and(|f| body_any(f, pred))
        }
        Expr::Throw { value, .. } | Expr::Format { value, .. } => expr_any(value, pred),
        Expr::Unary { rhs, .. } => expr_any(rhs, pred),
        Expr::Binary { lhs, rhs, .. } => expr_any(lhs, pred) || expr_any(rhs, pred),
        Expr::Println { arg, .. } => arg.as_deref().is_some_and(|a| expr_any(a, pred)),
        Expr::Call { args, .. } | Expr::New { args, .. } => args.iter().any(|a| expr_any(a, pred)),
        Expr::Method { recv, args, .. } => {
            expr_any(recv, pred) || args.iter().any(|a| expr_any(a, pred))
        }
        Expr::CompoundAssign { target, value, .. } => {
            expr_any(target, pred) || expr_any(value, pred)
        }
        Expr::Copy { recv, updates, .. } => {
            expr_any(recv, pred) || updates.iter().any(|(_, v)| expr_any(v, pred))
        }
        Expr::If { cond, then, els } => {
            expr_any(cond, pred)
                || expr_any(then, pred)
                || els.as_deref().is_some_and(|x| expr_any(x, pred))
        }
        Expr::Block(stmts) => body_any(stmts, pred),
        Expr::Match { scrut, arms } => {
            expr_any(scrut, pred)
                || arms.iter().any(|a| {
                    a.guard.as_ref().is_some_and(|g| expr_any(g, pred)) || body_any(&a.body, pred)
                })
        }
        Expr::ForYield { enums, body } | Expr::ForEach { enums, body } => {
            enums.iter().any(|en| enum_any(en, pred)) || expr_any(body, pred)
        }
        Expr::Lambda { body, .. } => expr_any(body, pred),
        Expr::Tuple(elems) | Expr::Collection { elems, .. } => {
            elems.iter().any(|el| expr_any(el, pred))
        }
        Expr::Int(_)
        | Expr::Long(_)
        | Expr::Float(_)
        | Expr::Float32(_)
        | Expr::Str(_)
        | Expr::Char(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::MainArg { .. }
        | Expr::MainArgv
        | Expr::Placeholder
        | Expr::Var(_) => false,
    }
}

/// Whether a `for` enumerator's bounds / step / collection / guard satisfy `pred`.
fn enum_any(e: &ForEnum, pred: &impl Fn(&Expr) -> bool) -> bool {
    match e {
        ForEnum::Gen {
            start, end, step, ..
        } => {
            expr_any(start, pred)
                || expr_any(end, pred)
                || step.as_ref().is_some_and(|s| expr_any(s, pred))
        }
        ForEnum::GenColl { coll, .. } => expr_any(coll, pred),
        ForEnum::Guard(c) => expr_any(c, pred),
        ForEnum::Val { value, .. } => expr_any(value, pred),
        ForEnum::ValPat { value, .. } => expr_any(value, pred),
    }
}

/// True if any statement in `body` (recursively) evaluates a `__rust_compile`
/// call — the desugar target of a `rust { ... }` block.
fn body_has_ffi(body: &[Stmt]) -> bool {
    body_any(
        body,
        &|e| matches!(e, Expr::Call { name, .. } if name == RUST_COMPILE),
    )
}

/// True if a statement list contains a `try` anywhere (including inside nested
/// expressions), or builds a `scala.util.Try`, whose combinators catch what
/// their function throws. This is what arms the per-statement unwind checks.
fn body_has_try(stmts: &[Stmt]) -> bool {
    body_any(stmts, &|e| match e {
        Expr::Try { .. } => true,
        Expr::Call { name, .. } | Expr::New { name, .. } => {
            matches!(name.as_str(), "Success" | "Failure")
        }
        Expr::Method { name, .. } => name == "toTry",
        _ => false,
    })
}

/// True if a statement list builds a collection under an explicit ordering.
fn body_has_explicit_ordering(stmts: &[Stmt]) -> bool {
    body_any(
        stmts,
        &|e| matches!(e, Expr::Call { name, .. } if name == crate::parser::WITH_ORDERING),
    )
}

/// True if a statement list contains a `return` inside something that becomes a
/// LAMBDA body — an explicit lambda, or a `for`/`for … yield` comprehension,
/// which desugars to `foreach`/`map` closures after this scan runs. Such a
/// `return` is non-local: it travels the unwind path, so the per-statement
/// checks must be armed even in a program with no `try`.
fn body_has_lambda_return(stmts: &[Stmt]) -> bool {
    body_any(stmts, &|e| match e {
        Expr::Lambda { body, .. } | Expr::ForEach { body, .. } | Expr::ForYield { body, .. } => {
            expr_has_return(body)
        }
        _ => false,
    })
}

/// Whether a lambda/comprehension body contains a `return` statement anywhere.
///
/// A statement-level walk, because `body_any` only tests EXPRESSIONS and a
/// `return` is a statement — and the block that holds it is often a bare
/// `Vec<Stmt>` (an `if` branch, a `while` body), never an `Expr::Block`.
fn expr_has_return(e: &Expr) -> bool {
    // Any nested block reached through a sub-expression counts too, which is
    // what the recursive `expr_any` walk covers.
    expr_any(e, &|inner| match inner {
        Expr::Block(stmts) => stmts_have_return(stmts),
        Expr::Try {
            body,
            catches,
            finalizer,
        } => {
            stmts_have_return(body)
                || catches.iter().any(|a| stmts_have_return(&a.body))
                || finalizer.as_deref().is_some_and(stmts_have_return)
        }
        _ => false,
    })
}

/// Whether a statement list holds a `return` at any nesting depth.
fn stmts_have_return(stmts: &[Stmt]) -> bool {
    stmts.iter().any(|s| match &s.kind {
        StmtKind::Return(_) => true,
        StmtKind::If { then, els, cond } => {
            stmts_have_return(then) || stmts_have_return(els) || expr_has_return(cond)
        }
        StmtKind::While { body, cond } => stmts_have_return(body) || expr_has_return(cond),
        StmtKind::Expr(e) => expr_has_return(e),
        StmtKind::Local { init, .. } => init.as_ref().is_some_and(expr_has_return),
        StmtKind::Destructure { init, .. } => expr_has_return(init),
        StmtKind::Assign { value, .. } => expr_has_return(value),
        StmtKind::PlaceAssign { place, value, .. } => {
            expr_has_return(place) || expr_has_return(value)
        }
        // Lifted into `Program::functions` before compiling; its own `return`s
        // are local to it, not to the enclosing body.
        StmtKind::DefDecl(_) | StmtKind::TypeDecl(_) => false,
    })
}

/// True if a statement list builds a mutable collection anywhere — a
/// `ListBuffer`/`ArrayBuffer` literal (which the parser already recognizes) or a
/// `scala.collection.mutable` factory call. Only such a program pays for the
/// run-time `+=` dispatch test in [`Compiler::compound_tail`]; every other one
/// keeps emitting a bare `Add`/`Sub`, so a counted loop stays trace-eligible.
fn body_has_mutable(stmts: &[Stmt]) -> bool {
    body_any(stmts, &|e| match e {
        Expr::Collection { ctor, .. } => mutable_buffer_literal(ctor),
        Expr::Method { recv, name, .. } => {
            name == "newBuilder" || mutable_module(recv) && mutable_ctor(name).is_some()
        }
        _ => false,
    })
}

/// Whether `scan` answers true for any statement list in the whole program —
/// the entry body, every hoisted `def`, and every class/object body and method.
fn program_any(
    prog: &Program,
    classes: &[ClassDecl],
    objects: &[ObjectDecl],
    scan: fn(&[Stmt]) -> bool,
) -> bool {
    scan(&prog.main)
        || prog.functions.iter().any(|f| scan(&f.body))
        || classes
            .iter()
            .any(|c| scan(&c.body) || c.methods.iter().any(|m| scan(&m.body)))
        || objects
            .iter()
            .any(|o| scan(&o.body) || o.methods.iter().any(|m| scan(&m.body)))
}

/// The operand of a lone `xs: _*` spread argument, if that is what `args` is.
fn spread_operand(args: &[Expr]) -> Option<Expr> {
    match args {
        [Expr::Collection { ctor, elems, .. }] if ctor == crate::parser::SPREAD => {
            elems.first().cloned()
        }
        _ => None,
    }
}

/// Marks the sequence or thunk a member call passes for a repeated or by-name
/// parameter, so the call is not packed a second time when it is lowered again.
const PACKED: &str = "$packed";

/// Whether a collection-literal constructor names a mutable collection.
fn mutable_buffer_literal(ctor: &str) -> bool {
    matches!(
        ctor,
        "ListBuffer"
            | "ArrayBuffer"
            | "Queue"
            | "PriorityQueue"
            | "Stack"
            | "ArrayDeque"
            | "StringBuilder"
            | "LinkedHashSet"
            | "LinkedHashMap"
            | "mutable.TreeSet"
            | "mutable.TreeMap"
            | "mutable.BitSet"
    )
}

/// Whether a constructor pattern names a *sequence* extractor (`case List(a, b)`)
/// rather than a case class. Only consulted when no user class shadows the name.
fn seq_pattern_ctor(name: &str) -> bool {
    matches!(name, "List" | "Seq" | "Vector" | "IndexedSeq" | "Array")
}

/// The caught type of a `catch` arm's type-test pattern. A bare `case e =>` /
/// `case _ =>` catches everything, which is `Throwable` — Scala infers exactly
/// that. Every other pattern is matched after the take (see `try_expr`).
fn catch_type_name(p: &Pattern) -> &str {
    match p {
        Pattern::Typed { ty, .. } => ty,
        _ => "Throwable",
    }
}

/// The name a `catch` arm binds the caught exception to, if any.
fn catch_binding(p: &Pattern) -> Option<&str> {
    match p {
        Pattern::Typed { name, .. } if name != "_" => Some(name),
        Pattern::Bind(name) => Some(name),
        _ => None,
    }
}

/// The compile-time value of a `by` step, when it is a (possibly negated)
/// integer literal. A known-sign step lets [`Compiler::lower_for`] emit a single
/// static bound test instead of branching on the sign every iteration — the
/// overwhelmingly common case (`by 2`, `by -1`). A literal `0` deliberately
/// returns `None`: it has no valid direction and is rejected at runtime by the
/// emitted step-zero guard, matching Scala's
/// `IllegalArgumentException: step cannot be 0.`
fn const_step(step: Option<&Expr>) -> Option<i64> {
    match step? {
        Expr::Int(n) if *n != 0 => Some(*n),
        Expr::Unary { op: UnOp::Neg, rhs } => match &**rhs {
            Expr::Int(n) if *n != 0 => Some(-*n),
            _ => None,
        },
        _ => None,
    }
}

/// The bound test of a range loop: `i < end` / `i <= end` ascending, `i > end` /
/// `i >= end` descending. Scala's `Range` flips the comparison with the step's
/// sign, so `10 to 1 by -3` counts down instead of yielding nothing.
fn range_test(inclusive: bool, descending: bool) -> Op {
    match (inclusive, descending) {
        (false, false) => Op::NumLt,
        (true, false) => Op::NumLe,
        (false, true) => Op::NumGt,
        (true, true) => Op::NumGe,
    }
}

// ── for-comprehension desugaring (collection generators) ────────────────────

/// The `scala.math.Ordering` companion members this frontend answers — the
/// per-type instances. All of them build the same natural ordering, because
/// `host::value_cmp` already orders each of these types the way Scala's instance
/// does; the member only picks the element TYPE, which is erased here.
const ORDERING_MEMBERS: &[&str] = &[
    "Int",
    "Long",
    "Short",
    "Byte",
    "Double",
    "Float",
    "String",
    "Char",
    "Boolean",
    "Unit",
    "BigInt",
    "BigDecimal",
    // The derived tuple orderings, element-wise under each component's
    // natural order (which is what `value_cmp` compares tuples by).
    "Tuple2",
    "Tuple3",
    "Tuple4",
    "Tuple5",
];

/// Whether `e` names a collection companion whose `from` builds what
/// `xs.to(companion)` answers, other than those [`factory_conversion`] covers.
fn is_collection_companion(e: &Expr) -> bool {
    match e {
        Expr::Var(n) => matches!(
            n.as_str(),
            "SortedSet"
                | "TreeSet"
                | "SortedMap"
                | "TreeMap"
                | "Map"
                | "ListMap"
                | "Stack"
                | "Queue"
                | crate::parser::IMMUTABLE_QUEUE
                | "LazyList"
                | "ArraySeq"
                | "ListBuffer"
                | "ArrayBuffer"
                | "ArrayDeque"
        ),
        Expr::Method {
            recv, name, args, ..
        } => {
            args.is_empty()
                && name.starts_with(char::is_uppercase)
                && (is_package_path(recv, &["mutable"])
                    || is_package_path(recv, &["immutable"])
                    || is_package_path(recv, &["collection", "mutable"])
                    || is_package_path(recv, &["collection", "immutable"])
                    || is_package_path(recv, &["scala", "collection", "mutable"])
                    || is_package_path(recv, &["scala", "collection", "immutable"]))
        }
        _ => false,
    }
}

/// Whether `ty` is `scala.util.boundary.Label[T]`.
fn is_boundary_label(ty: &str) -> bool {
    matches!(base_type(ty).as_str(), "Label" | "boundary.Label")
}

/// Whether `ty` is a final value class or `String`, so that two of them
/// written differently are different types.
fn is_value_type(ty: &str) -> bool {
    matches!(
        ty,
        "Int" | "Long" | "Double" | "Boolean" | "Char" | "String" | "Unit"
    )
}

/// `args` in parameter order for a callee whose explicit clause FOLLOWS an
/// implicit one (`def f(using c: Cf)(x: Int)`) when they fill exactly the
/// explicit parameters; each implicit position holds a placeholder.
fn aligned_args(sig: &[ParamSig], args: &[Expr]) -> Option<Vec<Expr>> {
    let first = sig.iter().position(|p| p.implicit_clause)?;
    let explicit = sig.iter().filter(|p| !p.implicit_clause).count();
    if explicit == first || args.len() != explicit {
        return None;
    }
    let mut written = args.iter();
    sig.iter()
        .map(|p| {
            if p.implicit_clause {
                Some(Expr::Null)
            } else {
                written.next().cloned()
            }
        })
        .collect()
}

/// The conversion that rebuilds a generic sequence as the collection named by
/// `owner` — how a companion factory's result gets the companion's own kind.
/// `None` for a companion that is not an `IterableFactory` over plain elements
/// (`Map`, whose factory members take key/value pairs instead).
fn factory_conversion(owner: &str) -> Option<&'static str> {
    Some(match owner {
        // Scala 3 `Seq` and `Iterable` are `List`; `IndexedSeq` is `Vector`.
        "List" | "Seq" | "Iterable" => "toList",
        "Vector" | "IndexedSeq" => "toVector",
        "Set" | "HashSet" => "toSet",
        "Array" => "toArray",
        "Iterator" => "iterator",
        _ => return None,
    })
}

/// The `IterableFactory` members a collection companion answers: `List.empty`,
/// `List.fill(n)(v)`, `Vector.tabulate(n)(f)`, `List.range(a, b[, step])`,
/// `List.concat(xs, …)` and `List.from(xs)`. Answers the expression they are
/// equivalent to, or `None` to leave the access on the ordinary dispatch path.
///
/// Each one DESUGARS to a construct this frontend already compiles rather than
/// getting its own builtin, so it inherits the existing element-type inference,
/// closure calling convention and per-kind builder for free, and cannot drift
/// from the combinator it is defined in terms of. `List.fill(n)(v)` becomes
/// `(0 until n).map(_ => v).toList`, which is not merely convenient: the fill
/// expression is BY-NAME in Scala and re-evaluated once per element, and putting
/// it in a lambda body is what preserves that for an effectful `v`.
fn companion_factory(owner: &str, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
    let m = |recv: Expr, name: &str, args: Vec<Expr>| Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args,
        line,
    };
    // `Either.cond(test, right, left)` — the factory that picks a side. Written
    // out as the `if` it is defined to be, which also keeps both branches
    // BY-NAME: only the side taken is evaluated, as in Scala.
    if owner == "Either" && name == "cond" && args.len() == 3 {
        return Some(Expr::If {
            cond: Box::new(args[0].clone()),
            then: Box::new(Expr::Call {
                name: "Right".to_string(),
                args: vec![args[1].clone()],
                line,
            }),
            els: Some(Box::new(Expr::Call {
                name: "Left".to_string(),
                args: vec![args[2].clone()],
                line,
            })),
        });
    }
    // `Iterator.single(x)` — a one-element iterator.
    if owner == "Iterator" && name == "single" && args.len() == 1 {
        return Some(m(
            Expr::Collection {
                targs: Vec::new(),
                ctor: "List".to_string(),
                elems: args.to_vec(),
            },
            "iterator",
            Vec::new(),
        ));
    }
    // `Range(a, b)` / `Range.inclusive(a, b)` and their stepped forms — see
    // [`range_factory`]. Answered before `factory_conversion`, which has no
    // entry for `Range`: a range is not rebuilt from a generic sequence, it IS
    // the `until`/`to` expression.
    if owner == "Range" {
        if let Some(e) = range_factory(name, args, line) {
            return Some(e);
        }
    }

    // `X.empty` is that collection's empty literal. It is answered before the
    // element-wise members so `Map.empty` works too, where `Map.fill` would need
    // pairs and is left alone.
    if name == "empty"
        && (factory_conversion(owner).is_some()
            || owner == "Map"
            || owner == "immutable.Queue"
            || crate::parser::sorted_ctor(owner).is_some())
    {
        let empty = Expr::Collection {
            targs: Vec::new(),
            ctor: crate::parser::sorted_ctor(owner)
                .unwrap_or(owner)
                .to_string(),
            elems: Vec::new(),
        };
        // `List.empty[Int](0)` is an APPLICATION of the empty list, not a
        // factory taking arguments: the type argument is absorbed and the
        // parenthesised list that follows is `apply`'s. Requiring an empty
        // argument list here left the whole shape unresolved — `List.empty[Int](0)`
        // reported `empty is not a member` where the reference raises
        // `IndexOutOfBoundsException: 0`, and `Map.empty[String,Int]("k")` hid
        // `NoSuchElementException: key not found: k` the same way.
        return Some(if args.is_empty() {
            empty
        } else {
            m(empty, "apply", args.to_vec())
        });
    }
    if name == "newBuilder" && args.is_empty() {
        let of = matches!(
            owner,
            "List" | "Seq" | "Vector" | "IndexedSeq" | "Set" | "Map" | "Array"
        );
        let list = |ctor: &str, elems| Expr::Collection {
            targs: Vec::new(),
            ctor: ctor.to_string(),
            elems,
        };
        let none = list(crate::parser::SPREAD, vec![list("List", Vec::new())]);
        return of.then(|| list(&format!("{owner}.newBuilder"), vec![none]));
    }
    // `Map.from(ps)(k)` arrives as one call of two arguments; the second
    // applies what the factory built.
    if let ("from", [xs, rest @ ..]) = (name, args) {
        if !rest.is_empty() {
            let built = companion_factory(owner, name, std::slice::from_ref(xs), line)?;
            return Some(m(built, "apply", rest.to_vec()));
        }
    }
    // `Map.from(ps)`, `SortedSet.from(xs)`: the factory over a spread source.
    if let ("from", [xs]) = (name, args) {
        let ctor = crate::parser::sorted_ctor(owner).or(match owner {
            "Map" | "ArraySeq" | crate::parser::IMMUTABLE_QUEUE => Some(owner),
            _ => None,
        });
        if let Some(ctor) = ctor {
            return Some(Expr::Collection {
                targs: Vec::new(),
                ctor: ctor.to_string(),
                elems: vec![Expr::Collection {
                    targs: Vec::new(),
                    ctor: crate::parser::SPREAD.to_string(),
                    elems: vec![xs.clone()],
                }],
            });
        }
    }
    let conv = factory_conversion(owner)?;
    let rebuild = |e: Expr| m(e, conv, Vec::new());
    // `0 until n`, the index sequence `fill`/`tabulate` are defined over.
    let indices = |n: &Expr| m(Expr::Int(0), "until", vec![n.clone()]);
    Some(match (name, args) {
        ("fill", [n, v]) => {
            // The parameter name is not a legal Scala identifier, so the fill
            // expression cannot accidentally refer to (or be shadowed by) it.
            let f = Expr::Lambda {
                params: vec!["_$fill".to_string()],
                body: Box::new(v.clone()),
                partial: false,
            };
            rebuild(m(indices(n), "map", vec![f]))
        }
        ("tabulate", [n, f]) => rebuild(m(indices(n), "map", vec![f.clone()])),
        // The two-dimensional forms, `Array.tabulate(r, c)((i, j) => …)` and
        // `List.fill(r, c)(v)`: a collection of `r` rows, each itself built by
        // the same factory over `c` columns.
        ("tabulate" | "fill", [rows, cols, f]) => {
            let (i, j) = ("_$row".to_string(), "_$col".to_string());
            let cell = if name == "tabulate" {
                m(
                    typed_literal(f, Some("(Int,Int)=>?")),
                    "apply",
                    vec![Expr::Var(i.clone()), Expr::Var(j.clone())],
                )
            } else {
                f.clone()
            };
            let row = rebuild(m(
                indices(cols),
                "map",
                vec![Expr::Lambda {
                    params: vec![j],
                    body: Box::new(cell),
                    partial: false,
                }],
            ));
            rebuild(m(
                indices(rows),
                "map",
                vec![Expr::Lambda {
                    params: vec![i],
                    body: Box::new(row),
                    partial: false,
                }],
            ))
        }
        // `Seq`/`IndexedSeq`/`Iterable.range` answer the `NumericRange` itself:
        // `IterableFactory.range` is `from(NumericRange(start, end, step))`,
        // and those factories' `from` return an `IndexedSeq` unchanged.
        ("range", [a, b, ..]) if matches!(owner, "Seq" | "IndexedSeq" | "Iterable") => {
            let r = m(a.clone(), "until", vec![b.clone()]);
            let r = match args.get(2) {
                Some(step) => m(r, "by", vec![step.clone()]),
                None => r,
            };
            m(r, crate::parser::NUMERIC_RANGE, Vec::new())
        }
        ("range", [a, b]) => rebuild(m(a.clone(), "until", vec![b.clone()])),
        ("range", [a, b, step]) => rebuild(m(
            m(a.clone(), "until", vec![b.clone()]),
            "by",
            vec![step.clone()],
        )),
        ("from", [xs]) => rebuild(xs.clone()),
        // `List.iterate(start, len)(f)` — `start` and the next `len - 1`
        // applications of `f`, which runs exactly that many times: the prefix
        // of `LazyList.iterate(start)(f)` it is defined as.
        ("iterate", [start, len, f]) => rebuild(m(
            m(
                Expr::Var("LazyList".to_string()),
                "iterate",
                vec![start.clone(), f.clone()],
            ),
            "take",
            vec![len.clone()],
        )),
        // `List.unfold(init)(f)` — `f` returns `Some((elem, next))` until it
        // returns `None`. Defined as the elements of the memoized
        // `LazyList.iterate(f(init))(_.flatMap(p => f(p._2)))` up to its first
        // `None`, so `f` runs once per element plus the final `None`.
        ("unfold", [init, f]) => {
            let lam = |p: &str, body: Expr| Expr::Lambda {
                params: vec![p.to_string()],
                body: Box::new(body),
                partial: false,
            };
            let var = |p: &str| Expr::Var(p.to_string());
            let next = lam(
                "_$uo",
                m(
                    var("_$uo"),
                    "flatMap",
                    vec![lam(
                        "_$up",
                        m(f.clone(), "apply", vec![m(var("_$up"), "_2", vec![])]),
                    )],
                ),
            );
            let chain = m(
                Expr::Var("LazyList".to_string()),
                "iterate",
                vec![m(f.clone(), "apply", vec![init.clone()]), next],
            );
            let defined = m(
                chain,
                "takeWhile",
                vec![lam("_$ud", m(var("_$ud"), "isDefined", vec![]))],
            );
            rebuild(m(
                defined,
                "map",
                vec![lam("_$ug", m(m(var("_$ug"), "get", vec![]), "_1", vec![]))],
            ))
        }
        ("concat", [first, rest @ ..]) => rebuild(
            rest.iter()
                .fold(first.clone(), |acc, x| m(acc, "++", vec![x.clone()])),
        ),
        _ => return None,
    })
}

/// The `scala.collection.immutable.Range` companion's two factories, as the
/// operator-spelled range this frontend already builds: `Range(a, b)` is
/// `a until b`, `Range.inclusive(a, b)` is `a to b`, and the three-argument form
/// of either appends `by step`.
///
/// Desugared rather than given its own builtin for the same reason
/// [`companion_factory`] desugars: the `until`/`to`/`by` path already carries
/// the empty/inexact `toString`, the `step cannot be 0.` requirement, the
/// descending-step comparison flip and the `Range`-derived collection kind, and
/// a second construction path for the same value could only drift from it.
fn range_factory(name: &str, args: &[Expr], line: u32) -> Option<Expr> {
    let preposition = match name {
        "apply" => "until",
        "inclusive" => "to",
        _ => return None,
    };
    let m = |recv: Expr, name: &str, arg: Expr| Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args: vec![arg],
        line,
    };
    Some(match args {
        [a, b] => m(a.clone(), preposition, b.clone()),
        [a, b, step] => m(m(a.clone(), preposition, b.clone()), "by", step.clone()),
        _ => return None,
    })
}

/// Whether a declared type is `Any`, one of the supertypes an integer is
/// widened to on the way there, or a union of integer types (`Int | Long`),
/// whose values only a type test tells apart.
fn is_any_type(ty: &str) -> bool {
    let integer = |t: &&str| matches!(t.trim(), "Int" | "Long" | "Short" | "Byte");
    matches!(
        ty.trim(),
        "Any" | "AnyVal" | "Matchable" | "AnyRef" | "Object" | "java.lang.Object"
    ) || ty.split('|').filter(integer).count() > 1
}

/// A type name's last dotted segment (`collection.immutable.List` is `List`).
fn simple_type_name_of(ty: &str) -> &str {
    let t = ty.trim();
    t.rsplit('.').next().unwrap_or(t)
}

/// The top-level comma-separated parts of a type-argument list (`String, Map[A,
/// B]` is two parts).
pub(crate) fn split_type_args(s: &str) -> Vec<&str> {
    let (mut depth, mut start, mut out) = (0usize, 0usize, Vec::new());
    for (i, c) in s.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                out.push(s[start..i].trim());
                start = i + 1;
            }
            _ => {}
        }
    }
    out.push(s[start..].trim());
    out
}

/// The internal call [`Compiler::extension_by_runtime_type`] probes a real
/// member through: `(receiver, name, args…)`, lowered to `MEMBER_SOFT`. The
/// leading space keeps it out of every name a program can write.
const MEMBER_SOFT_CALL: &str = " member$soft";
/// The internal call answering whether that probe found no member.
const MEMBER_MISSED_CALL: &str = " member$missed";
/// The internal call answering whether a receiver's class has a member,
/// `(receiver, name)`, lowered to `HAS_MEMBER`.
const MEMBER_HAS_CALL: &str = " member$has";

/// Whether evaluating `e` twice is indistinguishable from evaluating it once:
/// a name, a literal, a function literal, or a tuple of those.
fn side_effect_free(e: &Expr) -> bool {
    match e {
        Expr::Var(_)
        | Expr::Int(_)
        | Expr::Long(_)
        | Expr::Float(_)
        | Expr::Float32(_)
        | Expr::Str(_)
        | Expr::Bool(_)
        | Expr::Char(_)
        | Expr::Lambda { .. } => true,
        Expr::Tuple(xs) => xs.iter().all(side_effect_free),
        _ => false,
    }
}

/// The result width of an integral member of a `java.lang` box — the JDK
/// declares each as `int` or `long`, so `Integer.MAX_VALUE + 1` wraps at 32
/// bits exactly as `Int.MaxValue + 1` does. `None` for every member that does
/// not answer an integer (`toHexString`, `valueOf`'s box, …), which leaves its
/// width unproven rather than typing a `String` as an `Int`.
fn java_box_member_width(module: &str, member: &str) -> Option<NumTy> {
    // Answered as `int` by every integral box.
    const INT_EVERYWHERE: &[&str] = &[
        "SIZE",
        "BYTES",
        "bitCount",
        "numberOfLeadingZeros",
        "numberOfTrailingZeros",
        "signum",
        "compare",
        "compareUnsigned",
        "hashCode",
    ];
    // Answered at the box's own width (`int` on `Integer`, `long` on `Long`).
    const OWN_WIDTH: &[&str] = &[
        "MAX_VALUE",
        "MIN_VALUE",
        "sum",
        "max",
        "min",
        "reverse",
        "reverseBytes",
        "highestOneBit",
        "lowestOneBit",
        "rotateLeft",
        "rotateRight",
        "divideUnsigned",
        "remainderUnsigned",
    ];
    let own = match module {
        "java.Integer" => NumTy::Int,
        "java.Long" => NumTy::Long,
        // `Short`/`Byte` values widen to `Int` in any arithmetic.
        "java.Short" | "java.Byte" => {
            return matches!(
                member,
                "MAX_VALUE" | "MIN_VALUE" | "SIZE" | "BYTES" | "compare"
            )
            .then_some(NumTy::Int);
        }
        _ => return None,
    };
    if INT_EVERYWHERE.contains(&member) {
        return Some(NumTy::Int);
    }
    match member {
        "parseInt" if own == NumTy::Int => Some(NumTy::Int),
        "parseLong" if own == NumTy::Long => Some(NumTy::Long),
        _ => OWN_WIDTH.contains(&member).then_some(own),
    }
}

/// The bound named by a numeric companion object — `Int.MaxValue`,
/// `Long.MinValue`, and the sub-`Int` widths Scala also exposes. Returns `None`
/// for anything else, which leaves the access on the ordinary dispatch path.
fn companion_bound(owner: &str, member: &str) -> Option<i64> {
    let max = match owner {
        "Int" => i64::from(i32::MAX),
        "Long" => i64::MAX,
        "Short" => i64::from(i16::MAX),
        "Byte" => i64::from(i8::MAX),
        _ => return None,
    };
    let min = match owner {
        "Int" => i64::from(i32::MIN),
        "Long" => i64::MIN,
        "Short" => i64::from(i16::MIN),
        "Byte" => i64::from(i8::MIN),
        _ => return None,
    };
    match member {
        "MaxValue" => Some(max),
        "MinValue" => Some(min),
        _ => None,
    }
}

/// The static WIDTH of a numeric expression.
///
/// Scala's `Int` is 32 bits and its `Long` is 64, and the two are the same
/// runtime representation here (an `i64`), so the only way to tell them apart is
/// statically. That is what this answers, and it is what decides whether an
/// arithmetic result gets wrapped back to 32 bits.
///
/// The default is deliberately [`NumTy::Unknown`], not [`NumTy::Int`]: wrapping
/// is emitted as a shift pair, and a shift applied to a `Double` or a `String`
/// would destroy it. So a width is claimed only where it is PROVEN, and an
/// unproven expression keeps the 64-bit behaviour this frontend had before.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
enum NumTy {
    /// Provably a 32-bit `Int`: arithmetic on it wraps.
    Int,
    /// Provably a 64-bit `Long`: arithmetic on it does not wrap.
    Long,
    /// Provably a 32-bit `Float`: arithmetic on it is performed at single
    /// precision and it renders through `Float.toString`.
    ///
    /// fusevm has one floating representation, so a `Float` is a `Double` KEPT
    /// at 32-bit precision — and keeping it there is a static obligation, not a
    /// runtime property. Every value that becomes one is rounded where it
    /// becomes one (the `f` literal, `.toFloat`, a `Float` parameter's incoming
    /// argument), every operation on one is performed at 32 bits, and every
    /// crossing into a `String` renders at 32 bits. This variant is what says
    /// where all three happen.
    Float32,
    /// A `Double`, a `String`, a collection, or a value whose type this frontend
    /// cannot recover. Never narrowed.
    #[default]
    Unknown,
}

/// Everything the width analysis knows about one binding.
///
/// Scala reads a width off the static type, and most of the positions this
/// frontend used to miss are ones where the width does not appear on the binding
/// at all: it appears on the binding's ELEMENT (`xs: List[Int]`, which is what
/// types `x` in `xs.map(x => …)` and what `xs.sum` answers) or on its CLASS
/// (`c: Box`, which is what types `c.n`). Carrying all three together means the
/// existing save/restore of [`Compiler::widths`] on entry to every function,
/// method, constructor and lambda body keeps working untouched.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
struct Width {
    /// The binding's own numeric width.
    num: NumTy,
    /// For a collection, the width of its ELEMENTS; [`NumTy::Unknown`] otherwise.
    elem: NumTy,
    /// For an instance of a user-declared class, that class's name, which is how
    /// a field or method access on it recovers a width.
    cls: Option<String>,
    /// The conversion a value assigned to this binding must pass through, when
    /// it was declared at one of the two floating widths — see
    /// [`declared_conv`]. `Float` and `Double` are distinct runtime values, so
    /// `var d: Double = 0.0; d = 0.1f` has to widen at the assignment exactly
    /// as the declaration did.
    conv: Option<Conv>,
    /// `Byte` or `Short` for a binding of one of the two narrow integral types,
    /// which [`NumTy`] folds into `Int` because their arithmetic IS `Int`
    /// arithmetic. What still tells them apart is the boxed class a
    /// `java.util.Formatter` argument carries (see [`crate::host::IntBox`]).
    narrow: Option<crate::host::IntBox>,
    /// The binding's static type as text (`List[Int]`), from its annotation or
    /// else its initializer, where [`Compiler::static_type_name`] can name
    /// one: what types a method call on it (`xs.headOption` is `Option[Int]`)
    /// for type-argument inference.
    ty: Option<String>,
    /// The type as far as widths need it (see [`shape`]), which may be proven
    /// where [`Self::ty`] is not.
    shape: Option<String>,
}

impl Width {
    /// A binding whose only known property is its own width.
    fn num(n: NumTy) -> Width {
        Width {
            num: n,
            ..Width::default()
        }
    }
}

/// The function literal `e` with its declared type `ty` attached, which types
/// its parameters; any other expression as it is.
fn typed_literal(e: &Expr, ty: Option<&str>) -> Expr {
    match (e, ty) {
        (Expr::Lambda { .. }, Some(ty)) if ty.contains("=>") && !ty.contains(CONTEXT_ARROW) => {
            Expr::Call {
                name: crate::parser::TYPED.to_string(),
                args: vec![e.clone(), Expr::Str(ty.to_string())],
                line: 0,
            }
        }
        _ => e.clone(),
    }
}

impl NumTy {
    /// The type of this width.
    fn name(self) -> Option<&'static str> {
        match self {
            NumTy::Int => Some("Int"),
            NumTy::Long => Some("Long"),
            NumTy::Float32 => Some("Float"),
            NumTy::Unknown => None,
        }
    }

    /// The width of a binary numeric result, under Scala's promotion rule: two
    /// `Int`s stay `Int`, and a `Long` on either side promotes the whole
    /// expression to `Long` (so `2147483647 + 1L` is 2147483648, not a wrap).
    /// Anything unproven poisons the result, because a `Double` or `String`
    /// operand means this was never integer arithmetic at all.
    /// `Float` sits above both integer widths and below `Double`: `1.5f + 1` and
    /// `1.5f + 1L` are `Float`, and `1.5f + 1.0` is `Double`. The `Double` half
    /// needs no rule of its own — a `Double` is [`NumTy::Unknown`] here, and an
    /// unproven operand already poisons the result, which for a `Float` operand
    /// means falling back to the 64-bit arithmetic that is exactly right.
    fn combine(self, other: NumTy) -> NumTy {
        match (self, other) {
            (NumTy::Int, NumTy::Int) => NumTy::Int,
            (NumTy::Long, NumTy::Int | NumTy::Long) | (NumTy::Int, NumTy::Long) => NumTy::Long,
            (NumTy::Float32, NumTy::Float32 | NumTy::Int | NumTy::Long)
            | (NumTy::Int | NumTy::Long, NumTy::Float32) => NumTy::Float32,
            _ => NumTy::Unknown,
        }
    }
}

/// Fold a sequence of operand widths under [`NumTy::combine`]. An EMPTY
/// sequence answers [`NumTy::Unknown`]: `List()` and `Nil` name no element type,
/// and claiming one would narrow whatever was later put in them.
fn combine_all(mut widths: impl Iterator<Item = NumTy>) -> NumTy {
    match widths.next() {
        Some(first) => widths.fold(first, NumTy::combine),
        None => NumTy::Unknown,
    }
}

/// The collection literals whose elements are values (as opposed to `Map`'s
/// key/value pairs, which have two widths and no single element type).
/// The members of `scala.io.StdIn` that [`crate::host::STDIN_READ`] reads.
/// What an import (`import scala.io.StdIn._`) of the object binds.
const STDIN_MEMBERS: &[&str] = &[
    "readLine",
    "readInt",
    "readLong",
    "readShort",
    "readByte",
    "readDouble",
    "readFloat",
    "readBoolean",
    "readChar",
];

/// The members `scala.math` provides, which is what a wildcard over it binds.
/// Mirrors `host::math_member`'s own match, so the two cannot drift into a
/// wildcard that binds a name the runtime then refuses.
const MATH_MEMBERS: &[&str] = &[
    "Pi",
    "PI",
    "E",
    "abs",
    "signum",
    "max",
    "min",
    "round",
    "floor",
    "ceil",
    "rint",
    "sqrt",
    "cbrt",
    "exp",
    "log",
    "log10",
    "pow",
    "hypot",
    "sin",
    "cos",
    "tan",
    "asin",
    "acos",
    "atan",
    "atan2",
    "toRadians",
    "toDegrees",
    "addExact",
    "subtractExact",
    "multiplyExact",
    "incrementExact",
    "decrementExact",
    "negateExact",
    "absExact",
    "toIntExact",
];

/// The members `scala.collection.mutable` provides. The collection factories
/// are what a program reaches for through a wildcard over it.
const MUTABLE_MEMBERS: &[&str] = &[
    "Set",
    "HashSet",
    "Map",
    "HashMap",
    "ListBuffer",
    "ArrayBuffer",
    "Buffer",
    "Queue",
    "Stack",
    "ArrayDeque",
    "LinkedHashSet",
    "LinkedHashMap",
    "StringBuilder",
    "PriorityQueue",
];

const SEQ_CTORS: &[&str] = &[
    "List",
    "Seq",
    "Vector",
    "Array",
    "IndexedSeq",
    "Set",
    "HashSet",
    "ListBuffer",
    "ArrayBuffer",
    "Buffer",
    "Iterable",
    "Iterator",
];

/// Niladic methods whose result is one ELEMENT of the receiver, so they take the
/// receiver's element width. Only `sum` and `product` can leave the 32-bit range
/// (see [`NARROW_AFTER_METHODS`]); the rest are here so they can type an
/// enclosing expression.
const ELEM_RESULT_METHODS: &[&str] =
    &["sum", "product", "max", "min", "head", "last", "headOption"];

/// The width of an expression that carries its type on its face, with no
/// bindings consulted. Used where a width is needed before any scope exists —
/// class field initializers, indexed once at registration.
fn literal_width(e: &Expr) -> NumTy {
    match e {
        Expr::Int(_) | Expr::Char(_) => NumTy::Int,
        Expr::Long(_) => NumTy::Long,
        Expr::Float32(_) => NumTy::Float32,
        Expr::Unary {
            op: UnOp::Neg | UnOp::Complement,
            rhs,
        } => literal_width(rhs),
        Expr::Binary {
            op: BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod,
            lhs,
            rhs,
        } => literal_width(lhs).combine(literal_width(rhs)),
        _ => NumTy::Unknown,
    }
}

/// Methods that call a one-parameter lambda once per ELEMENT of the receiver,
/// so the parameter takes the receiver's element width.
const ELEMENT_TRAVERSALS: &[&str] = &[
    "map",
    "flatMap",
    "filter",
    "filterNot",
    "withFilter",
    "foreach",
    "exists",
    "forall",
    "count",
    "find",
    "takeWhile",
    "dropWhile",
    "sortBy",
    "maxBy",
    "minBy",
    "groupBy",
    "partition",
    "partitionMap",
    "span",
    "indexWhere",
    "lastIndexWhere",
    "segmentLength",
];

/// Niladic combinators that answer a collection with the SAME element type.
const ELEM_PRESERVING_NILADIC: &[&str] = &[
    "reverse",
    "sorted",
    "distinct",
    "tail",
    "init",
    "toList",
    "toVector",
    "toSeq",
    "toArray",
    "toSet",
    "toBuffer",
    "toIndexedSeq",
    "flatten",
];

/// One-argument combinators that answer a collection with the SAME element type.
/// `map` is deliberately absent — see [`Compiler::method_elem_ty`].
const ELEM_PRESERVING_MONADIC: &[&str] = &[
    "filter",
    "filterNot",
    "withFilter",
    "take",
    "drop",
    "takeWhile",
    "dropWhile",
    "takeRight",
    "dropRight",
    "sortBy",
    "sortWith",
    "diff",
    "intersect",
];

/// The element width a declared collection type names — the `Int` of
/// `List[Int]`. Answers [`NumTy::Unknown`] for a type with no argument clause,
/// for a `Map` (two widths, no single element), and for a nested collection.
fn declared_element_width(ty: &str) -> NumTy {
    let Some(open) = ty.find('[') else {
        return NumTy::Unknown;
    };
    if !SEQ_CTORS.contains(&ty[..open].trim_start_matches("=>").trim()) {
        return NumTy::Unknown;
    }
    let inner = ty[open + 1..].trim_end_matches(']');
    // A comma means several type arguments and a `[` a nested collection;
    // neither names one element width.
    if inner.contains(',') || inner.contains('[') {
        return NumTy::Unknown;
    }
    declared_width(inner)
}

/// The width a declared type name denotes, for `val x: Long = …` and a `def`
/// parameter's mandatory annotation.
/// The conversion builtin a declared floating type asks of a value reaching it,
/// or `None` for every type that needs none.
/// A declared type reduced to the form implicit resolution compares: no
/// by-name arrow, no surrounding space, and no space inside a type-argument
/// list, so `Sh[ Int ]` and `Sh[Int]` are one type.
/// Replace each type parameter in `ty` with what it was inferred to be.
/// `Sh[A]` with `A = Int` becomes `Sh[Int]`; a parameter with no binding is
/// left alone, and the resolution that follows then reports it unresolved.
pub(crate) fn substitute_type(ty: &str, subst: &[(String, String)]) -> String {
    let mut out = String::with_capacity(ty.len());
    let mut word = String::new();
    for ch in ty.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            word.push(ch);
            continue;
        }
        push_substituted(&mut out, &word, subst);
        word.clear();
        out.push(ch);
    }
    push_substituted(&mut out, &word, subst);
    // `F[A]` with `F` bound to the partially applied `State[Int]`.
    out.replace("][", ",")
}

/// The sequence a repeated parameter declared `ty` (`Int*`) takes `args` as.
/// Its elements are expected to have the declared type, unless that is one of
/// the callee's type parameters `vars`.
fn repeated(args: Vec<Expr>, ty: Option<&str>, vars: &[String]) -> Expr {
    let elem = ty.map(|t| normalize_type(t.trim().trim_end_matches('*')));
    let elem = elem.filter(|t| !type_words(t).iter().any(|w| vars.contains(w)));
    Expr::Collection {
        ctor: "ArraySeq".to_string(),
        elems: match &elem {
            Some(t) => expect_elements(args, &[t]),
            None => args,
        },
        targs: elem.into_iter().collect(),
    }
}

/// Whether `f` is the lambda of [`FOR_IDENTITY`], typed or not.
fn is_for_identity(f: &Expr) -> bool {
    match f {
        Expr::Lambda { params, .. } => matches!(params.as_slice(), [p] if p == FOR_IDENTITY),
        Expr::Call { name, args, .. } if name == crate::parser::TYPED => {
            args.first().is_some_and(is_for_identity)
        }
        _ => false,
    }
}

/// The names a type's text mentions.
pub(crate) fn type_words(ty: &str) -> Vec<String> {
    ty.split(|c: char| !c.is_alphanumeric() && c != '_')
        .filter(|w| !w.is_empty())
        .map(str::to_string)
        .collect()
}

/// Append `word`, replaced by its binding when it is a bound type parameter.
fn push_substituted(out: &mut String, word: &str, subst: &[(String, String)]) {
    match subst.iter().find(|(p, _)| p == word) {
        Some((_, t)) => out.push_str(t),
        None => out.push_str(word),
    }
}

/// A declared type's base name, with type arguments dropped: `List[A]` is
/// `List`. Extension selection compares base names, since the arguments are a
/// typing concern this frontend does not model.
/// The function a `scala.Function` combinator builds from its first argument,
/// or `None` for a name that is not one. The rest of `args` (a folded trailing
/// application) is the caller's to apply.
///
/// * `tupled(f)` — `f.tupled`.
/// * `untupled(f)` — `(a, b, …) => f((a, b, …))`, at whatever arity it is
///   applied (see [`crate::host::UNTUPLED_METHOD`]).
/// * `const(x)` — `_ => x`; `x` is evaluated once, when the function is built,
///   as the eta-expansion of `def const[T, U](x: T)(y: U): T` lifts it.
/// * `chain(fs)` — `x => fs.foldLeft(x)((x, f) => f(x))`, the library body.
fn function_combinator(name: &str, args: &[Expr], line: u32) -> Option<Expr> {
    let first = args.first()?.clone();
    let var = |n: &str| Expr::Var(n.to_string());
    let lambda = |params: &[&str], body: Expr| Expr::Lambda {
        params: params.iter().map(|p| p.to_string()).collect(),
        body: Box::new(body),
        partial: false,
    };
    // `{ val <name> = first; <body> }` — binds the argument once.
    let bind_first = |name: &str, body: Expr| {
        Expr::Block(vec![
            Stmt {
                line,
                kind: StmtKind::Local {
                    is_val: true,
                    is_lazy: false,
                    ty: None,
                    name: name.to_string(),
                    init: Some(first.clone()),
                },
            },
            Stmt {
                line,
                kind: StmtKind::Expr(body),
            },
        ])
    };
    let method = |recv: Expr, name: &str, args: Vec<Expr>| Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args,
        line,
    };
    Some(match name {
        "tupled" => method(first, "tupled", Vec::new()),
        "untupled" => method(first, crate::host::UNTUPLED_METHOD, Vec::new()),
        "const" => bind_first("$fn_const", lambda(&["$fn_y"], var("$fn_const"))),
        "chain" => {
            let step = lambda(
                &["$fn_acc", "$fn_f"],
                Expr::Call {
                    name: "$fn_f".to_string(),
                    args: vec![var("$fn_acc")],
                    line,
                },
            );
            let body = method(var("$fn_fs"), "foldLeft", vec![var("$fn_x"), step]);
            bind_first("$fn_fs", lambda(&["$fn_x"], body))
        }
        _ => return None,
    })
}

/// The synthetic call a `LazyList` factory lowers to; its last argument is the
/// tag naming which rule to build.
const LAZYLIST_CALL: &str = "lazylist$";

/// Whether `e` names the `LazyList` companion.
fn is_lazylist_companion(e: &Expr) -> bool {
    matches!(e, Expr::Var(n) if n == "LazyList" || n == "Stream")
}

/// The single type argument of a `C[A]` type, or `None` when the type has none
/// or has more than one. One argument is the whole of what
/// [`Compiler::infer_type_args`] can bind: with two there is nothing to say
/// which of them a `List`-shaped argument's elements stand for.
fn type_arg_of(ty: &str) -> Option<String> {
    let open = ty.find('[')?;
    let inner = ty[open + 1..].strip_suffix(']')?.trim();
    if inner.contains(',') || inner.is_empty() {
        return None;
    }
    Some(inner.to_string())
}

/// The class whose instance an unannotated `def`'s body ends by constructing
/// (`def +(o: V) = V(x + o.x)`).
fn built_class(body: &[Stmt]) -> Option<String> {
    match &body.last()?.kind {
        StmtKind::Expr(Expr::New { name, .. } | Expr::Call { name, .. }) => Some(name.clone()),
        _ => None,
    }
}

fn base_type(ty: &str) -> String {
    let t = ty.trim();
    match t.find('[') {
        Some(i) => t[..i].trim().to_string(),
        None => t.to_string(),
    }
}

pub(crate) fn normalize_type(ty: &str) -> String {
    let ty: String = ty
        .trim_start_matches("=>")
        .chars()
        .filter(|c| !c.is_whitespace())
        .collect();
    match ty.find("[[") {
        Some(at) => partial_application(&ty, at + 1).unwrap_or(ty),
        None => ty,
    }
}

/// `ty` with the type lambda at `at` written as the constructor it partially
/// applies: `Monad[[A]=>State[S,A]]` is `Monad[State[S]]`, and `[A]=>List[A]`
/// is `List`. `None` unless the lambda's parameters are its body's last type
/// arguments, in order.
fn partial_application(ty: &str, at: usize) -> Option<String> {
    let (params, rest) = ty[at + 1..].split_once("]=>")?;
    let mut depth = 0;
    let end = rest.find(|c| {
        depth += match c {
            '[' | '(' => 1,
            ']' | ')' => -1,
            _ => 0,
        };
        depth < 0 || (depth == 0 && c == ',')
    })?;
    let (body, tail) = rest.split_at(end);
    let (head, args) = body.strip_suffix(']')?.split_once('[')?;
    let args = split_type_args(args);
    let params = split_type_args(params);
    let fixed = args.len().checked_sub(params.len())?;
    if args[fixed..] != params[..] {
        return None;
    }
    let applied = match fixed {
        0 => head.to_string(),
        _ => format!("{head}[{}]", args[..fixed].join(",")),
    };
    Some(format!("{}{applied}{tail}", &ty[..at]))
}

/// The conversion a value passes through on its way into a position declared
/// `ty` — see [`declared_conv`].
#[derive(Clone, Debug, PartialEq, Eq)]
enum Conv {
    /// A width builtin (`SF32` / `SF64`), applied to the value or, for a
    /// one-layer sequence type, to each element.
    Width(u16),
    /// The declared type itself, walked at run time by `host::SCONV_SHAPE`:
    /// a `Map`'s keys and values, an `Option`'s or `Either`'s content, a
    /// tuple's slots and nested collections each convert to their own type
    /// argument.
    Shape(String),
    /// `Unit`: Scala's value discarding (SLS 6.26.1). An expression whose
    /// expected type is `Unit` is evaluated and its value dropped for `()`, so
    /// `def f(): Unit = { 5 }` answers `()` and `val u: Unit = buf += 1` holds
    /// `()`.
    Unit,
}

fn declared_conv(ty: Option<&str>) -> Option<Conv> {
    let ty = ty.map(|t| t.trim_start_matches("=>").trim())?;
    if matches!(ty, "Unit" | "scala.Unit") {
        return Some(Conv::Unit);
    }
    // One collection layer counts: the ELEMENTS of a `List[Double]` are what
    // carry the width, and the conversion applies to them (see
    // `host::conv_elementwise`).
    let inner = match (ty.find('['), ty.strip_suffix(']')) {
        (Some(open), Some(_)) if SEQ_CTORS.contains(&&ty[..open]) => &ty[open + 1..ty.len() - 1],
        _ => ty,
    };
    match inner {
        "Float" => return Some(Conv::Width(crate::host::SF32)),
        "Double" => return Some(Conv::Width(crate::host::SF64)),
        _ => {}
    }
    // `BigInt` anywhere in the type: an integral value assigned to one is
    // widened by Scala's implicit `int2bigInt`, which the host performs.
    if ty
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w == "BigInt")
        && !ty.contains("=>")
    {
        return Some(Conv::Shape(ty.to_string()));
    }
    // A structured type with a floating width somewhere inside it. Scala widens
    // at every layer the expected type reaches: `val m: Map[String, Double] =
    // Map("a" -> 1)` holds `1.0`.
    let structured = ty.contains('[') || ty.starts_with('(');
    let floating = ty
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w == "Double" || w == "Float");
    // A function type converts nothing: its result widens inside the body.
    (structured && floating && !ty.contains("=>")).then(|| Conv::Shape(ty.to_string()))
}

/// The narrow integral type a declared type names, if it names one.
fn declared_narrow(ty: &str) -> Option<crate::host::IntBox> {
    match ty.trim_start_matches("=>").trim() {
        "Byte" => Some(crate::host::IntBox::Byte),
        "Short" => Some(crate::host::IntBox::Short),
        _ => None,
    }
}

fn declared_width(ty: &str) -> NumTy {
    // A by-name parameter is spelled `=> Int`; the arrow is part of the string.
    match ty.trim_start_matches("=>").trim() {
        "Int" | "Short" | "Byte" | "Integer" => NumTy::Int,
        "Long" => NumTy::Long,
        "Float" => NumTy::Float32,
        _ => NumTy::Unknown,
    }
}

/// Method names whose result is an `Int` REGARDLESS of the receiver's width —
/// lengths, indices, counts and comparisons. Scala types every one of these as
/// `Int`, so an arithmetic expression built from them wraps at 32 bits.
const INT_RESULT_METHODS: &[&str] = &[
    "length",
    "size",
    "knownSize",
    "toInt",
    // `Byte` and `Short` have no arithmetic of their own — both widen to `Int`
    // the moment they enter an expression — so a `toByte`/`toShort` result types
    // its enclosing arithmetic exactly as a `toInt` does. Without this,
    // `128.toByte + 1` was computed at an unproven width instead of wrapping at
    // 32 bits.
    "toByte",
    "toShort",
    "indexOf",
    "lastIndexOf",
    "indexWhere",
    "lastIndexWhere",
    "segmentLength",
    "count",
    "hashCode",
    "compareTo",
    "compare",
    "compareToIgnoreCase",
    "asDigit",
    "productArity",
    "groupCount",
];

/// Method names that PRESERVE the receiver's width — `Int.abs` is an `Int`,
/// `Long.abs` is a `Long`. The bitwise and shift operators belong here too: they
/// are already evaluated at the receiver's width by the host.
const WIDTH_PRESERVING_METHODS: &[&str] = &["abs", "unary_~", "<<", ">>", ">>>"];

/// Method names whose result takes the WIDER of the receiver and the argument —
/// the numeric operators in their method spelling (`n.+(1)`, `a max b`).
const WIDTH_COMBINING_METHODS: &[&str] = &["+", "-", "*", "/", "%", "max", "min", "&", "|", "^"];

/// Method names whose result must be wrapped back to 32 bits when it is an
/// `Int`. Deliberately NOT every `Int`-typed method: a `length` or an `indexOf`
/// cannot leave the range, and wrapping it would cost four ops on every call for
/// no change in answer. These are the ones that genuinely overflow — the
/// arithmetic operators in method spelling, `abs` (at `Int.MinValue`), `toInt`,
/// which is Scala's explicit narrowing conversion, `Math.floorDiv` (at
/// `Int.MinValue / -1`), and the two folds over a collection that accumulate —
/// `sum` and `product` overflow on a long enough `List[Int]` however small its
/// elements are.
const NARROW_AFTER_METHODS: &[&str] = &[
    "toInt", "abs", "floorDiv", "+", "-", "*", "/", "%", "sum", "product",
];

/// The parameter count of a `scala.math`/`java.lang.Math` METHOD, `None` for a
/// constant (`Pi`, `E`) or a name that is not one — what decides whether an
/// argument-less selection is eta-expanded into a function value.
fn math_method_arity(name: &str) -> Option<usize> {
    match name {
        "abs" | "signum" | "sqrt" | "cbrt" | "exp" | "expm1" | "log" | "log10" | "log1p"
        | "floor" | "ceil" | "rint" | "round" | "sin" | "cos" | "tan" | "asin" | "acos"
        | "atan" | "sinh" | "cosh" | "tanh" | "toRadians" | "toDegrees" | "ulp"
        | "incrementExact" | "decrementExact" | "negateExact" | "absExact" | "toIntExact" => {
            Some(1)
        }
        "max" | "min" | "pow" | "hypot" | "atan2" | "floorDiv" | "floorMod" | "IEEEremainder"
        | "addExact" | "subtractExact" | "multiplyExact" => Some(2),
        _ => None,
    }
}

/// Whether `e` names a math module — `math`/`scala.math` or `Math`/
/// `java.lang.Math` — and which of the two. These are namespaces, not values, so
/// a member access on one lowers to the math builtin rather than to receiver
/// dispatch. `Some(true)` is the `java.lang.Math` spelling.
fn math_module(e: &Expr) -> Option<bool> {
    match e {
        Expr::Var(n) if n == "math" => Some(false),
        Expr::Var(n) if n == "Math" => Some(true),
        Expr::Method {
            recv, name, args, ..
        } if args.is_empty() => {
            if name == "math" && matches!(&**recv, Expr::Var(p) if p == "scala") {
                Some(false)
            } else if name == "Math" && is_java_lang(recv) {
                Some(true)
            } else {
                None
            }
        }
        _ => None,
    }
}

/// Whether `e` names the `scala.collection.mutable` package — spelled
/// `mutable`, `collection.mutable` or `scala.collection.mutable`. A member
/// access on one is a mutable-collection factory, not a receiver method, so
/// `mutable.Set(1, 2)` builds a `mutable.HashSet` where a bare `Set(1, 2)`
/// builds the immutable one.
fn mutable_module(e: &Expr) -> bool {
    match e {
        Expr::Var(n) => n == "mutable",
        Expr::Method {
            recv, name, args, ..
        } if args.is_empty() && name == "mutable" => match &**recv {
            Expr::Var(p) => p == "collection",
            Expr::Method {
                recv, name, args, ..
            } => {
                args.is_empty()
                    && name == "collection"
                    && matches!(&**recv, Expr::Var(p) if p == "scala")
            }
            _ => false,
        },
        _ => false,
    }
}

/// The constructor a BARE collection name denotes when it was brought in by a
/// selector import of the mutable package. `Set` and `Map` are excluded: bare,
/// they are the immutable ones.
fn bare_mutable_ctor(name: &str) -> Option<&'static str> {
    match name {
        "Set" | "HashSet" | "Map" | "HashMap" => None,
        // Bare, a tree name is the immutable one this frontend has always built.
        "TreeSet" | "SortedSet" | "TreeMap" | "SortedMap" | "BitSet" => None,
        other => mutable_ctor(other),
    }
}

/// The collection constructor a `scala.collection.mutable` member names, if it
/// is one this frontend builds.
fn mutable_ctor(name: &str) -> Option<&'static str> {
    // `LinkedHashSet`/`LinkedHashMap` are deliberately absent: they keep
    // insertion order, so mapping them onto the hash-table ones would mis-run.
    Some(match name {
        "ListBuffer" => "ListBuffer",
        "ArrayBuffer" | "Buffer" => "ArrayBuffer",
        "Set" | "HashSet" => "mutable.Set",
        "Map" | "HashMap" => "mutable.Map",
        "Queue" => "Queue",
        "PriorityQueue" => "PriorityQueue",
        "Stack" => "Stack",
        "ArrayDeque" => "ArrayDeque",
        "StringBuilder" => "StringBuilder",
        // The linked forms keep INSERTION order rather than the hash table's, so
        // they are their own representation ([`crate::host`]'s `HashRep::Linked`)
        // and never an alias for the table-ordered ones.
        "LinkedHashSet" => "LinkedHashSet",
        "LinkedHashMap" => "LinkedHashMap",
        // The trees keep KEY order and are updated in place: `HashRep::MutSorted`
        // (`HashRep::BitSet` for a `BitSet`), never the immutable `TreeSet`.
        "TreeSet" | "SortedSet" => "mutable.TreeSet",
        "TreeMap" | "SortedMap" => "mutable.TreeMap",
        "BitSet" => "mutable.BitSet",
        _ => return None,
    })
}

/// Whether `e` names the `scala.math.Ordering` companion — spelled `Ordering`,
/// `math.Ordering` or `scala.math.Ordering`.
fn is_ordering_module(e: &Expr) -> bool {
    match e {
        Expr::Var(n) => n == "Ordering",
        Expr::Method {
            recv, name, args, ..
        } => args.is_empty() && name == "Ordering" && math_module(recv) == Some(false),
        _ => false,
    }
}

/// The boxed-primitive / `String` companion `e` names, if it is one. Scala's own
/// two namespaces stay apart: a bare `Int`/`Long`/`Double`/… is the SCALA
/// companion (which has `MaxValue` but no `parseInt`), while `Integer`,
/// `Character` and anything under `java.lang` are the JDK boxes (which have
/// `MAX_VALUE` and the statics). A `java.`-prefixed answer marks the latter.
fn boxed_module(e: &Expr) -> Option<String> {
    /// The Scala value-class companions, and `BigInt`'s.
    const SCALA: &[&str] = &[
        "Int",
        "Long",
        "Short",
        "Byte",
        "Char",
        "Double",
        "Float",
        "Boolean",
        "BigInt",
        "BigDecimal",
    ];
    /// The `java.lang` boxes, plus `String`.
    const JAVA: &[&str] = &[
        "Integer",
        "Long",
        "Short",
        "Byte",
        "Character",
        "Double",
        "Float",
        "Boolean",
        "String",
    ];
    match e {
        // `Integer`, `Character` and `String` name no Scala companion, so an
        // unqualified use of one can only be the `java.lang` box.
        Expr::Var(n) if n == "Integer" || n == "Character" || n == "String" => {
            Some(format!("java.{n}"))
        }
        Expr::Var(n) if SCALA.contains(&n.as_str()) => Some(n.clone()),
        Expr::Method {
            recv, name, args, ..
        } if args.is_empty() && is_java_lang(recv) && JAVA.contains(&name.as_str()) => {
            Some(format!("java.{name}"))
        }
        _ => None,
    }
}

/// Whether `e` is the `java.lang` package prefix.
fn is_java_lang(e: &Expr) -> bool {
    matches!(e, Expr::Method { recv, name, args, .. }
        if name == "lang" && args.is_empty() && matches!(&**recv, Expr::Var(p) if p == "java"))
}

/// Splice every concrete member a singleton `object` inherits into the object
/// itself.
///
/// A `class` instance is a host-heap record, so a supertype's method body is
/// compiled once and dispatched with the instance as `this`. An `object` has no
/// record: its `val`s are program globals and its `def`s are statically
/// dispatched subroutines. So `object X extends T` gets T's concrete members by
/// *copying* them into X, exactly as if they had been written in X's body — the
/// members then compile in the object's own name scope, where a `val` is a
/// global and a sibling `def` is `X$name`.
///
/// A member X declares itself wins (an `override`), and among supertypes the
/// linearization order decides. Inherited `val`s are prepended base-most first,
/// so a supertype's initializer runs before the body that may read it.
fn inherit_into_objects(
    objects: &mut [ObjectDecl],
    classes: &[ClassDecl],
    lin: &HashMap<String, Vec<String>>,
) {
    let by_name: HashMap<&str, &ClassDecl> = classes.iter().map(|c| (c.name.as_str(), c)).collect();
    for od in objects.iter_mut() {
        let Some(mro) = lin.get(&od.name) else {
            continue;
        };
        let mut have_methods: HashSet<&str> = od.methods.iter().map(|m| m.name.as_str()).collect();
        let mut have_vals: HashSet<String> = od.body.iter().filter_map(local_name).collect();
        let mut inherited_methods = Vec::new();
        let mut inherited_vals: Vec<Vec<Stmt>> = Vec::new();
        // `extends C(args)`: `C`'s constructor parameters are fields of the
        // singleton, bound to the arguments (or their defaults) before any
        // body `val` of `C` initializes.
        let mut ctor_vals = Vec::new();
        if let Some(sup) = od
            .parents
            .first()
            .filter(|_| !od.super_args.is_empty())
            .and_then(|p| by_name.get(p.as_str()))
        {
            for (i, p) in sup.params.iter().enumerate() {
                let init = od
                    .super_args
                    .get(i)
                    .cloned()
                    .or_else(|| sup.param_defaults.get(i).cloned().flatten());
                if have_vals.insert(p.clone()) {
                    ctor_vals.push(Stmt {
                        line: 0,
                        kind: StmtKind::Local {
                            is_val: true,
                            is_lazy: false,
                            ty: sup.param_tys.get(i).cloned().flatten(),
                            name: p.clone(),
                            init,
                        },
                    });
                }
            }
        }
        for anc in mro.iter().skip(1) {
            let Some(parent) = by_name.get(anc.as_str()) else {
                continue;
            };
            for m in &parent.methods {
                if !m.is_abstract && have_methods.insert(&m.name) {
                    inherited_methods.push(m.clone());
                }
            }
            let vals: Vec<Stmt> = parent
                .body
                .iter()
                .filter(|s| local_name(s).is_some_and(|n| have_vals.insert(n)))
                .cloned()
                .collect();
            inherited_vals.push(vals);
        }
        // `have_methods` borrows `od.methods`; release it before extending.
        drop(have_methods);
        od.methods.extend(inherited_methods);
        let mut body: Vec<Stmt> = ctor_vals;
        body.extend(inherited_vals.into_iter().rev().flatten());
        body.append(&mut od.body);
        od.body = body;
    }
}

/// The name a `val`/`var` declaration statement binds, if `s` is one.
fn local_name(s: &Stmt) -> Option<String> {
    match &s.kind {
        StmtKind::Local { name, .. } => Some(name.clone()),
        _ => None,
    }
}

/// Whether an enumerator is a collection generator (`x <- List(…)`).
fn is_coll_gen(e: &ForEnum) -> bool {
    matches!(e, ForEnum::GenColl { .. } | ForEnum::ValPat { .. })
}

/// Desugar a `for` comprehension containing a collection generator into a
/// `.map`/`.flatMap`/`.withFilter`/`.foreach` chain (Scala's translation):
///
/// * `for (x <- e) yield b`            → `e.map(x => b)`
/// * `for (x <- e) b`      (foreach)   → `e.foreach(x => b)`
/// * `for (x <- e if g; …) …`          → `e.withFilter(x => g)` then continue
/// * `for (x <- e; rest…) yield b`     → `e.flatMap(x => <for rest yield b>)`
/// * `for (case p <- e) …`             → `e.withFilter(<p matches>)` then continue
///
/// A range generator (`i <- a to b`) is materialized to a `List` first.
fn desugar_for(enums: &[ForEnum], body: &Expr, is_yield: bool) -> Expr {
    let (pat, mut src) = gen_source(&enums[0]);
    // A `case` generator's pattern is refutable, so Scala filters the source by
    // it before binding — that is what makes a non-matching element skipped
    // rather than a `MatchError`.
    if matches!(
        enums[0],
        ForEnum::GenColl {
            filtering: true,
            ..
        }
    ) {
        src = method(src, "withFilter", vec![pattern_test(&pat)]);
    }
    // Guards immediately after the generator become `withFilter` on its source.
    let mut i = 1;
    while let Some(ForEnum::Guard(g)) = enums.get(i) {
        src = method(src, "withFilter", vec![lambda1(&pat, g.clone())]);
        i += 1;
    }
    // A run of value definitions (`y = e`, `(p, q) = e`) after the generator.
    let run_end = i + enums[i..]
        .iter()
        .take_while(|e| matches!(e, ForEnum::Val { .. } | ForEnum::ValPat { .. }))
        .count();
    if run_end > i {
        // Followed by another generator or by the body, the definitions become
        // local `val`s of the generator's lambda — `xs.flatMap(x => { val y =
        // e; … })`, not a tuple threaded through an extra `map`. The reference
        // calls `map` exactly once for `for (x <- w; y = f(x)) yield y` and
        // `flatMap` exactly once for `for (x <- w; y = f(x); z <- g(y)) …`,
        // which a user-defined collection observes.
        if !matches!(enums.get(run_end), Some(ForEnum::Guard(_))) {
            let rest = &enums[run_end..];
            let mut stmts: Vec<Stmt> = enums[i..run_end]
                .iter()
                .map(|e| Stmt {
                    line: 0,
                    kind: match e {
                        ForEnum::Val { name, value } => StmtKind::Local {
                            is_val: true,
                            is_lazy: false,
                            ty: None,
                            name: name.clone(),
                            init: Some(value.clone()),
                        },
                        ForEnum::ValPat { pat, value } => StmtKind::Destructure {
                            pat: pat.clone(),
                            init: value.clone(),
                        },
                        _ => unreachable!("the run holds only value definitions"),
                    },
                })
                .collect();
            let tail = if rest.is_empty() {
                body.clone()
            } else {
                desugar_for(rest, body, is_yield)
            };
            stmts.push(Stmt {
                line: 0,
                kind: StmtKind::Expr(tail),
            });
            let m = match (rest.is_empty(), is_yield) {
                (true, true) => "map",
                (true, false) => "foreach",
                (false, true) => "flatMap",
                (false, false) => "foreach",
            };
            return method(src, m, vec![lambda1(&pat, Expr::Block(stmts))]);
        }
        // A guard after the definitions reads them, so the reference pairs the
        // value onto the generator and filters the pair:
        //   `for (x <- xs; y = e; if g; rest)` → `for ((x, y) <- xs.map(x => (x, e)); if g; rest)`
        // The pair carries the generator's element THROUGH unchanged (read from
        // the mapping lambda's own parameter), so the rewritten generator can
        // re-destructure it with the very same pattern. Recursing on the
        // rewritten list handles the next definition of a run.
        let (alias_pat, value) = match &enums[i] {
            ForEnum::Val { name, value } => (Pattern::Bind(name.clone()), value.clone()),
            ForEnum::ValPat { pat, value } => (pat.clone(), value.clone()),
            _ => unreachable!("the run holds only value definitions"),
        };
        let paired = Expr::Tuple(vec![gen_elem_expr(&pat), value]);
        let mut rewritten = vec![ForEnum::GenColl {
            pat: Pattern::Tuple(vec![pat.clone(), alias_pat]),
            coll: method(src, "map", vec![lambda1(&pat, paired)]),
            // A refutable pattern has already been filtered out by the
            // `withFilter` above and cannot fail here.
            filtering: false,
        }];
        rewritten.extend_from_slice(&enums[i + 1..]);
        return desugar_for(&rewritten, body, is_yield);
    }
    let rest = &enums[i..];
    if rest.is_empty() {
        // `for (x <- w) yield x` is `w` itself when `w` is a user collection
        // (the reference does not call its `map`); a built-in still maps.
        if is_yield && matches!((&pat, body), (Pattern::Bind(n), Expr::Var(v)) if n == v) {
            let id = Expr::Lambda {
                params: vec![FOR_IDENTITY.to_string()],
                body: Box::new(Expr::Var(FOR_IDENTITY.to_string())),
                partial: false,
            };
            return method(src, "map", vec![id]);
        }
        let m = if is_yield { "map" } else { "foreach" };
        method(src, m, vec![lambda1(&pat, body.clone())])
    } else {
        let inner = desugar_for(rest, body, is_yield);
        // Nested yield collects via `flatMap`; nested foreach nests `foreach`.
        let m = if is_yield { "flatMap" } else { "foreach" };
        method(src, m, vec![lambda1(&pat, inner)])
    }
}

/// A one-argument predicate answering whether its argument matches `pat` —
/// `x => x match { case pat => true; case _ => false }`.
///
/// This is the `withFilter` a `for (case pat <- xs)` generator runs before
/// binding, and it is why the pattern may fail without raising: the wildcard arm
/// answers `false` for exactly the elements a non-`case` generator would have
/// hit a `MatchError` on.
fn pattern_test(pat: &Pattern) -> Expr {
    let name = "$forpat".to_string();
    let arm = |p: Pattern, v: bool| MatchArm {
        pat: p,
        guard: None,
        body: vec![Stmt {
            line: 0,
            kind: StmtKind::Expr(Expr::Bool(v)),
        }],
    };
    Expr::Lambda {
        params: vec![name.clone()],
        body: Box::new(Expr::Match {
            scrut: Box::new(Expr::Var(name)),
            arms: vec![arm(pat.clone(), true), arm(Pattern::Wildcard, false)],
        }),
        partial: false,
    }
}

/// The element a [`lambda1`] over `pat` received, as an expression readable from
/// inside that lambda's body: its parameter. [`lambda1`] names that parameter
/// after a plain binder and `$forpat` for every other shape, so this mirrors the
/// same choice — the two must agree.
fn gen_elem_expr(pat: &Pattern) -> Expr {
    Expr::Var(match pat {
        Pattern::Bind(n) => n.clone(),
        _ => "$forpat".to_string(),
    })
}

/// The `(bound name, source-collection expr)` of a generator enumerator. A range
/// generator is wrapped in the `$range_list` materialization call.
fn gen_source(e: &ForEnum) -> (Pattern, Expr) {
    match e {
        ForEnum::GenColl { pat, coll, .. } => (pat.clone(), coll.clone()),
        ForEnum::Gen {
            name,
            start,
            end,
            inclusive,
            step,
        } => (
            Pattern::Bind(name.clone()),
            Expr::Call {
                name: RANGE_LIST_CALL.to_string(),
                // An absent `by` materializes with the implicit step of 1, so
                // the host builtin has a single 4-argument shape.
                args: vec![
                    start.clone(),
                    end.clone(),
                    Expr::Bool(*inclusive),
                    step.clone().unwrap_or(Expr::Int(1)),
                ],
                line: 0,
            },
        ),
        // Scala requires the first enumerator to be a generator, so neither of
        // these can open a comprehension.
        ForEnum::Guard(_) => unreachable!("a comprehension does not begin with a guard"),
        ForEnum::Val { .. } | ForEnum::ValPat { .. } => {
            unreachable!("a comprehension does not begin with a value definition")
        }
    }
}

/// Whether every value this function body can answer is a *pair literal* —
/// `(a, b)` or the `a -> b` sugar.
///
/// Scala picks a `map`/`collect` result's builder from the function's **static**
/// result type: over a `Map`, a pair result rebuilds a `Map` and anything else
/// falls back to `immutable.Iterable`'s builder, which is `List`. The runtime
/// can read that off the results it produced — except when there are none, where
/// `Map[K,V]().map(f)` and a `collect` that matched nothing are indistinguishable
/// at run time. This flag travels with the closure to decide exactly that case;
/// with at least one result the host reads the results themselves.
fn yields_pairs(body: &Expr) -> bool {
    match body {
        Expr::Tuple(elems) => elems.len() == 2,
        Expr::Block(stmts) => match stmts.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => yields_pairs(e),
            _ => false,
        },
        Expr::Match { arms, .. } => arms.iter().all(|a| match a.body.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => yields_pairs(e),
            _ => false,
        }),
        Expr::If { then, els, .. } => {
            yields_pairs(then) && els.as_ref().is_some_and(|e| yields_pairs(e))
        }
        _ => false,
    }
}

/// The compile-time facts about a lambda body, packed into the single operand
/// `MAKE_CLOSURE`/`MAKE_PARTIAL` carries: bit 0 is [`yields_pairs`], bit 1 is
/// [`yields_chars`], bit 2 is [`yields_strings`]. One operand means a new fact
/// costs no change to the closure's stack layout.
fn body_flags(body: &Expr) -> i64 {
    i64::from(yields_pairs(body))
        | (i64::from(yields_chars(body)) << 1)
        | (i64::from(yields_strings(body)) << 2)
}

/// Whether this function body answers a `Char`.
///
/// `Char` is its own runtime type, so `String.map`/`collect` normally read
/// Scala's `Char => Char` vs `Char => B` overload split straight off the
/// results. The one case with no results to read is an EMPTY receiver, where
/// Scala still answers by static type — `"".map(_.toUpper)` is `""` but
/// `"".map(_.toString)` is `ArraySeq()`. Only the syntax can settle that, so
/// these are the shapes whose result type is `Char`: the element itself, a
/// `Char` literal, and the `Char`-returning methods.
fn yields_chars(body: &Expr) -> bool {
    match body {
        // The element flows straight through (`c => c`, `_`).
        Expr::Var(_) | Expr::Placeholder => true,
        Expr::Char(_) => true,
        Expr::Method { name, .. } => matches!(name.as_str(), "toUpper" | "toLower" | "toChar"),
        Expr::Block(stmts) => match stmts.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => yields_chars(e),
            _ => false,
        },
        Expr::Match { arms, .. } => arms.iter().all(|a| match a.body.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => yields_chars(e),
            _ => false,
        }),
        Expr::If { then, els, .. } => {
            yields_chars(then) && els.as_ref().is_some_and(|e| yields_chars(e))
        }
        _ => false,
    }
}

/// Whether every value this function body can answer is statically a `String`.
///
/// `String.flatMap` has the same empty-receiver problem as [`yields_chars`], but
/// splits on `Char => String` (concatenate) vs `Char => IterableOnce[B]` (build
/// a `Vector`), so it needs the `String` side rather than the `Char` side.
/// A trailing compound assignment read as the value of its block or body:
/// `{ buf += 1 }` is `buf`, as `buf += 1` in any other value position is (the
/// `+=` member's result, SLS 6.12.4), and `{ n += 1 }` is `()`. `None` for any
/// other statement.
fn compound_as_value(s: &Stmt) -> Option<Expr> {
    let (target, op, value) = match &s.kind {
        StmtKind::Assign { name, op, value } => (Expr::Var(name.clone()), *op, value),
        StmtKind::PlaceAssign { place, op, value } => (place.clone(), *op, value),
        _ => return None,
    };
    (op != AssignOp::Assign).then(|| Expr::CompoundAssign {
        target: Box::new(target),
        op,
        value: Box::new(value.clone()),
        line: s.line,
    })
}

/// The operands of the string concatenation `lhs + rhs`, flattened through
/// every left operand that is itself a concatenation (`(("a" + x) + y) + z` is
/// `"a"`, `x`, `y`, `z`), when the chain must compute them all before
/// rendering any: Scala compiles it to one `StringConcatFactory` call, so an
/// operand's text reflects whatever the operands AFTER it did (`s"$buf
/// ${buf += 1}"` shows the buffer grown, a `toString` that prints runs after
/// them). `None` when no operand after the first could have an effect — then
/// rendering as it goes is indistinguishable and the native `+` stays — or
/// when `lhs` is not statically a `String`.
fn deferred_concat<'e>(lhs: &'e Expr, rhs: &'e Expr) -> Option<Vec<&'e Expr>> {
    fn flatten<'e>(e: &'e Expr, out: &mut Vec<&'e Expr>) {
        match e {
            Expr::Binary {
                op: BinOp::Add,
                lhs,
                rhs,
            } if yields_strings(lhs) => {
                flatten(lhs, out);
                out.push(rhs);
            }
            other => out.push(other),
        }
    }
    fn effect_free(e: &Expr) -> bool {
        match e {
            Expr::Str(_)
            | Expr::Int(_)
            | Expr::Long(_)
            | Expr::Float(_)
            | Expr::Float32(_)
            | Expr::Char(_)
            | Expr::Bool(_)
            | Expr::Null
            | Expr::Var(_) => true,
            Expr::Format { value, .. } => effect_free(value),
            // Arithmetic and comparisons of such operands (`s"$i ${i * 2}"`).
            Expr::Binary { op, lhs, rhs } => {
                !matches!(op, BinOp::Cons | BinOp::LazyCons) && effect_free(lhs) && effect_free(rhs)
            }
            Expr::Unary { rhs, .. } => effect_free(rhs),
            _ => false,
        }
    }
    if !yields_strings(lhs) {
        return None;
    }
    let mut leaves = Vec::new();
    flatten(lhs, &mut leaves);
    leaves.push(rhs);
    let effects = leaves.iter().skip(1).any(|e| !effect_free(e));
    (effects && leaves.len() * 3 <= usize::from(u8::MAX)).then_some(leaves)
}

fn yields_strings(body: &Expr) -> bool {
    match body {
        Expr::Str(_) => true,
        Expr::Method { name, .. } => name == "toString" || name == "mkString",
        // A concatenation is a `String` as soon as either side is one.
        Expr::Binary {
            op: BinOp::Add,
            lhs,
            rhs,
        } => yields_strings(lhs) || yields_strings(rhs),
        Expr::Block(stmts) => match stmts.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => yields_strings(e),
            _ => false,
        },
        Expr::Match { arms, .. } => arms.iter().all(|a| match a.body.last().map(|s| &s.kind) {
            Some(StmtKind::Expr(e)) => yields_strings(e),
            _ => false,
        }),
        Expr::If { then, els, .. } => {
            yields_strings(then) && els.as_ref().is_some_and(|e| yields_strings(e))
        }
        _ => false,
    }
}

/// The `isDefinedAt` body of a `{ case … }` literal, derived from its `apply`
/// body: the same scrutinee, patterns and guards, with every arm body replaced
/// by `true` and a trailing `case _ => false` catching the rest.
///
/// Deriving it rather than re-parsing means the guards have already been through
/// [`crate::resolve`], so a guard that calls a block-local `def` or reads a
/// captured binding resolves identically in both bodies. Only the arm *bodies*
/// are dropped, which is exactly Scala's `applyOrElse`/`isDefinedAt` split: the
/// result expression never runs for an element the function is not defined at.
fn defined_at_body(body: &Expr) -> Option<Expr> {
    let Expr::Match { scrut, arms } = body else {
        return None;
    };
    let lit = |b: bool| MatchArm {
        pat: Pattern::Wildcard,
        guard: None,
        body: vec![Stmt {
            line: 0,
            kind: StmtKind::Expr(Expr::Bool(b)),
        }],
    };
    let mut tests: Vec<MatchArm> = arms
        .iter()
        .map(|a| MatchArm {
            pat: a.pat.clone(),
            guard: a.guard.clone(),
            ..lit(true)
        })
        .collect();
    tests.push(lit(false));
    Some(Expr::Match {
        scrut: scrut.clone(),
        arms: tests,
    })
}

/// Build the single-parameter function a desugared generator maps with. A plain
/// binder is `name => body`; a destructuring one becomes the pattern-matching
/// anonymous function `{ case pat => body }`, so `for ((k, v) <- m)` binds both.
fn lambda1(pat: &Pattern, body: Expr) -> Expr {
    let name = match pat {
        Pattern::Bind(n) => n.clone(),
        _ => "$forpat".to_string(),
    };
    let body = match pat {
        Pattern::Bind(_) => body,
        _ => Expr::Match {
            scrut: Box::new(Expr::Var(name.clone())),
            arms: vec![MatchArm {
                pat: pat.clone(),
                guard: None,
                body: vec![Stmt {
                    line: 0,
                    kind: StmtKind::Expr(body),
                }],
            }],
        },
    };
    Expr::Lambda {
        params: vec![name],
        body: Box::new(body),
        partial: false,
    }
}

/// Build a method call `recv.name(args)`.
fn method(recv: Expr, name: &str, args: Vec<Expr>) -> Expr {
    Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args,
        line: 0,
    }
}

// ── boxed-`var` analysis (closures that mutate an enclosing local) ──────────
//
// Captures are threaded BY VALUE, so a closure writing to a captured slot would
// write to its own copy and the enclosing frame would never see it. Scala solves
// this by boxing such a local (`scala.runtime.IntRef` and friends); so does this
// compiler, with one heap cell per boxed `var`. The analysis below finds exactly
// which locals need it, so every other local keeps a plain frame slot and the
// bytecode for a program with no mutating closure is unchanged.

/// The locals of one frame that a closure inside it ASSIGNS: declared as a `var`
/// directly in this frame, and written from inside a nested lambda.
fn boxed_vars(
    body: &[Stmt],
    by_name_callees: &HashSet<String>,
    default_refs: &HashMap<String, Vec<String>>,
) -> HashSet<String> {
    let mut scan = BoxScan::new(by_name_callees, default_refs);
    scan.block(body, false);
    scan.finish()
}

/// [`boxed_vars`] for a frame whose body is a single expression (a lambda body).
fn boxed_vars_expr(
    body: &Expr,
    by_name_callees: &HashSet<String>,
    default_refs: &HashMap<String, Vec<String>>,
) -> HashSet<String> {
    let mut scan = BoxScan::new(by_name_callees, default_refs);
    scan.expr(body, false);
    scan.finish()
}

/// One walk collecting both halves of [`boxed_vars`]: the `var`s declared in
/// this frame and the names assigned from inside a nested lambda.
struct BoxScan<'a> {
    declared: HashSet<String>,
    assigned_in_lambda: HashSet<String>,
    /// Names READ from inside a nested lambda. Paired with [`Self::assigned`],
    /// this is the other half of the capture problem: a write inside the closure
    /// is not the only way the two copies drift apart — a write OUTSIDE it,
    /// after the closure was built, does the same.
    read_in_lambda: HashSet<String>,
    /// Names assigned ANYWHERE in this frame, inside a lambda or not.
    assigned: HashSet<String>,
    /// See [`Compiler::by_name_callees`] — an argument in one of these calls is
    /// a thunk by the time it runs, so it is walked as a lambda body.
    by_name_callees: &'a HashSet<String>,
    /// See [`Compiler::default_refs`] — a call to one of these may splice in a
    /// default that passes a binding by reference.
    default_refs: &'a HashMap<String, Vec<String>>,
}

impl<'a> BoxScan<'a> {
    fn new(
        by_name_callees: &'a HashSet<String>,
        default_refs: &'a HashMap<String, Vec<String>>,
    ) -> Self {
        Self {
            declared: HashSet::new(),
            assigned_in_lambda: HashSet::new(),
            read_in_lambda: HashSet::new(),
            assigned: HashSet::new(),
            by_name_callees,
            default_refs,
        }
    }

    /// Walk with `own` bound by the construct being entered — a lambda's
    /// parameters, a `case` arm's pattern variables. Those SHADOW the frame's
    /// bindings of the same names, so a use of one inside is not a capture of
    /// the frame's: `(i: Int) => -i` and `case i: Int => i * 2` read their own
    /// `i`, not a `var i` the frame declares. Only what the walk ADDS is
    /// undone; a name already recorded outside stays recorded.
    fn shadowing(&mut self, own: &HashSet<String>, walk: impl FnOnce(&mut Self)) {
        let before = (
            self.read_in_lambda.clone(),
            self.assigned_in_lambda.clone(),
            self.assigned.clone(),
        );
        walk(self);
        for n in own {
            if !before.0.contains(n) {
                self.read_in_lambda.remove(n);
            }
            if !before.1.contains(n) {
                self.assigned_in_lambda.remove(n);
            }
            if !before.2.contains(n) {
                self.assigned.remove(n);
            }
        }
    }

    fn finish(self) -> HashSet<String> {
        // A local needs a cell when it is declared here as a `var`, it is
        // ASSIGNED at all (a name that never changes cannot drift), and a closure
        // in this frame touches it — writing it (the closure's copy would be the
        // one that changed) or reading it (the frame's copy would be).
        self.declared
            .iter()
            .filter(|n| {
                self.assigned.contains(*n)
                    && (self.assigned_in_lambda.contains(*n) || self.read_in_lambda.contains(*n))
            })
            .cloned()
            .collect()
    }

    /// `in_lambda` is true once the walk has entered a nested function body —
    /// a lambda literal, or a comprehension over a COLLECTION, which
    /// [`desugar_for`] turns into `map`/`foreach` closures. A comprehension over
    /// a range stays an inline counted loop, so its body is still this frame.
    fn block(&mut self, body: &[Stmt], in_lambda: bool) {
        for s in body {
            match &s.kind {
                StmtKind::Local {
                    name, init, is_val, ..
                } if !*is_val => {
                    if !in_lambda {
                        self.declared.insert(name.clone());
                    }
                    if let Some(e) = init {
                        self.expr(e, in_lambda);
                    }
                }
                StmtKind::Local { init, .. } => {
                    if let Some(e) = init {
                        self.expr(e, in_lambda);
                    }
                }
                StmtKind::Destructure { init, .. } => self.expr(init, in_lambda),
                StmtKind::Assign { name, value, .. } => {
                    self.assigned.insert(name.clone());
                    if in_lambda {
                        self.assigned_in_lambda.insert(name.clone());
                    }
                    self.expr(value, in_lambda);
                }
                // A place assignment mutates *through* a handle; it never
                // rebinds the name holding it, so nothing here needs boxing.
                StmtKind::PlaceAssign { place, value, .. } => {
                    self.expr(place, in_lambda);
                    self.expr(value, in_lambda);
                }
                StmtKind::Expr(e) => self.expr(e, in_lambda),
                StmtKind::If { cond, then, els } => {
                    self.expr(cond, in_lambda);
                    self.block(then, in_lambda);
                    self.block(els, in_lambda);
                }
                StmtKind::While { cond, body } => {
                    self.expr(cond, in_lambda);
                    self.block(body, in_lambda);
                }
                StmtKind::Return(e) => {
                    if let Some(e) = e {
                        self.expr(e, in_lambda);
                    }
                }
                // Lifted into `Program::functions` by `resolve` before compiling,
                // and scanned there as a frame of its own.
                StmtKind::DefDecl(_) | StmtKind::TypeDecl(_) => {}
            }
        }
    }

    fn expr(&mut self, e: &Expr, in_lambda: bool) {
        match e {
            Expr::NamedArg { value, .. } => self.expr(value, in_lambda),
            // `xs.map(x => n += x)` writes `n` from inside a closure exactly as
            // the statement form does, so it boxes `n` exactly as the statement
            // form does. Reading the value instead of discarding it changes
            // nothing about the write, and missing it here would leave the
            // closure updating its own copy.
            Expr::CompoundAssign { target, value, .. } => {
                if let Expr::Var(name) = &**target {
                    self.assigned.insert(name.clone());
                    if in_lambda {
                        self.assigned_in_lambda.insert(name.clone());
                    }
                }
                self.expr(target, in_lambda);
                self.expr(value, in_lambda);
            }
            // `xs ++= ys` on a `var` may rebind it (see
            // [`Compiler::var_bulk_assign`]), so it is a write like `+=`.
            Expr::Method {
                recv, name, args, ..
            } if matches!(name.as_str(), "++=" | "--=") && matches!(&**recv, Expr::Var(_)) => {
                if let Expr::Var(n) = &**recv {
                    self.assigned.insert(n.clone());
                    if in_lambda {
                        self.assigned_in_lambda.insert(n.clone());
                    }
                }
                self.expr(recv, in_lambda);
                for a in args {
                    self.expr(a, in_lambda);
                }
            }
            // A lambda's own parameters SHADOW the frame's bindings of the same
            // name: `(i: Int) => -i` reads its parameter, not a `var i` of the
            // enclosing frame, so its uses are not captures of that `var`.
            Expr::Lambda { params, body, .. } => {
                let own: HashSet<String> = params.iter().cloned().collect();
                self.shadowing(&own, |s| s.expr(body, true));
            }
            Expr::ForYield { enums, body } | Expr::ForEach { enums, body } => {
                let desugars = enums.iter().any(is_coll_gen);
                for en in enums {
                    match en {
                        ForEnum::Gen {
                            start, end, step, ..
                        } => {
                            self.expr(start, in_lambda);
                            self.expr(end, in_lambda);
                            if let Some(s) = step {
                                self.expr(s, in_lambda);
                            }
                        }
                        ForEnum::GenColl { coll, .. } => self.expr(coll, in_lambda),
                        ForEnum::Guard(g) => self.expr(g, in_lambda || desugars),
                        ForEnum::Val { value, .. } => self.expr(value, in_lambda || desugars),
                        ForEnum::ValPat { value, .. } => self.expr(value, in_lambda || desugars),
                    }
                }
                self.expr(body, in_lambda || desugars);
            }
            Expr::Block(stmts) => self.block(stmts, in_lambda),
            Expr::Try {
                body,
                catches,
                finalizer,
            } => {
                self.block(body, in_lambda);
                for a in catches {
                    let mut own = HashSet::new();
                    pattern_binds(&a.pat, &mut own);
                    self.shadowing(&own, |s| {
                        if let Some(g) = &a.guard {
                            s.expr(g, in_lambda);
                        }
                        s.block(&a.body, in_lambda);
                    });
                }
                if let Some(f) = finalizer {
                    self.block(f, in_lambda);
                }
            }
            // A pattern variable shadows the frame's binding of its name for
            // the arm, exactly as a lambda parameter does.
            Expr::Match { scrut, arms } => {
                self.expr(scrut, in_lambda);
                for a in arms {
                    let mut own = HashSet::new();
                    pattern_binds(&a.pat, &mut own);
                    self.shadowing(&own, |s| {
                        if let Some(g) = &a.guard {
                            s.expr(g, in_lambda);
                        }
                        s.block(&a.body, in_lambda);
                    });
                }
            }
            Expr::Throw { value, .. }
            | Expr::Format { value, .. }
            | Expr::Unary { rhs: value, .. } => self.expr(value, in_lambda),
            Expr::Binary { lhs, rhs, .. } => {
                self.expr(lhs, in_lambda);
                self.expr(rhs, in_lambda);
            }
            Expr::Println { arg, .. } => {
                if let Some(a) = arg {
                    self.expr(a, in_lambda);
                }
            }
            Expr::Call { name, args, .. } => {
                // An argument to a callee with a by-name parameter becomes a
                // thunk, so it runs in a frame of its own however it is written.
                let thunk = in_lambda || self.by_name_callees.contains(name);
                for a in args {
                    self.expr(a, thunk);
                }
                for n in self.default_refs.get(name).into_iter().flatten() {
                    self.assigned.insert(n.clone());
                    self.assigned_in_lambda.insert(n.clone());
                }
            }
            Expr::New { name, args, .. } => {
                // The same rule as a call: an argument to a BY-NAME constructor
                // parameter becomes a thunk, so a `var` it reads has to live in a
                // cell. Without this, `var n = 1; val h = new H(n * 10)` captured
                // n's value at construction and every later `h.get` answered it
                // again after `n` had moved on.
                let thunk = in_lambda || self.by_name_callees.contains(name);
                for a in args {
                    self.expr(a, thunk);
                }
            }
            Expr::Method {
                recv, args, name, ..
            } => {
                self.expr(recv, in_lambda);
                // `f(a)(b)` parses as `f(a).apply(b)`: the second clause of a
                // curried `def` whose parameters may be by-name.
                let curried = name == "apply"
                    && matches!(&**recv, Expr::Call { name: f, .. } if self.by_name_callees.contains(f));
                let thunk = in_lambda || curried || self.by_name_callees.contains(name);
                for a in args {
                    self.expr(a, thunk);
                }
            }
            Expr::Copy { recv, updates, .. } => {
                self.expr(recv, in_lambda);
                for (_, v) in updates {
                    self.expr(v, in_lambda);
                }
            }
            Expr::If { cond, then, els } => {
                self.expr(cond, in_lambda);
                self.expr(then, in_lambda);
                if let Some(x) = els {
                    self.expr(x, in_lambda);
                }
            }
            // A by-reference capture: the lifted `def` it is passed to writes the
            // binding, exactly as a closure assigning it would.
            Expr::Collection { ctor, elems, .. } if ctor == REF_CAPTURE => {
                if let [Expr::Var(name)] = elems.as_slice() {
                    self.assigned.insert(name.clone());
                    self.assigned_in_lambda.insert(name.clone());
                }
            }
            Expr::Tuple(elems) | Expr::Collection { elems, .. } => {
                for el in elems {
                    self.expr(el, in_lambda);
                }
            }
            Expr::Int(_)
            | Expr::Long(_)
            | Expr::Float(_)
            | Expr::Float32(_)
            | Expr::Str(_)
            | Expr::Char(_)
            | Expr::Bool(_)
            | Expr::Null
            | Expr::MainArg { .. }
            | Expr::MainArgv
            | Expr::Placeholder => {}
            // A `var` merely READ from inside a closure still needs a cell if
            // the enclosing frame later writes it: the capture is by value, so
            // the closure would keep answering the value the name had when it
            // was built. `var n = 1; val f = () => n * 10; n = 5; f()` answered
            // 10 twice where Scala answers 10 then 50.
            Expr::Var(name) => {
                if in_lambda {
                    self.read_in_lambda.insert(name.clone());
                }
            }
        }
    }
}

// ── free-variable analysis (lambda upvalue capture) ─────────────────────────

/// The names referenced free in a lambda `body` given its `params` — the
/// candidates for upvalue capture (the compiler keeps only those bound to an
/// enclosing frame slot). Over-reporting is harmless: a reported name that is not
/// an enclosing slot is filtered out at the capture site.
fn free_vars(params: &[String], body: &Expr) -> Vec<String> {
    let bound: HashSet<String> = params.iter().cloned().collect();
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    fv_expr(body, &bound, &mut out, &mut seen);
    out
}

/// Record `name` as free if it is neither bound in this scope nor already seen.
fn fv_note(name: &str, bound: &HashSet<String>, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    if !bound.contains(name) && seen.insert(name.to_string()) {
        out.push(name.to_string());
    }
}

/// Free-variable scan of a statement block (a fresh nested scope: `val`/`var`
/// declarations bind for the remainder of the block).
fn fv_block(
    stmts: &[Stmt],
    bound: &HashSet<String>,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    let mut b = bound.clone();
    for s in stmts {
        match &s.kind {
            StmtKind::Local { name, init, .. } => {
                if let Some(e) = init {
                    fv_expr(e, &b, out, seen);
                }
                b.insert(name.clone());
            }
            StmtKind::Destructure { pat, init } => {
                fv_expr(init, &b, out, seen);
                fv_pattern(pat, &b, out, seen);
                pattern_binds(pat, &mut b);
            }
            StmtKind::Assign { name, value, .. } => {
                fv_note(name, &b, out, seen);
                fv_expr(value, &b, out, seen);
            }
            // The target is an expression, so the handle it reads is a free
            // READ (`a` in `a(i) += 1`), already reported by scanning `place`.
            StmtKind::PlaceAssign { place, value, .. } => {
                fv_expr(place, &b, out, seen);
                fv_expr(value, &b, out, seen);
            }
            StmtKind::Expr(e) => fv_expr(e, &b, out, seen),
            StmtKind::If { cond, then, els } => {
                fv_expr(cond, &b, out, seen);
                fv_block(then, &b, out, seen);
                fv_block(els, &b, out, seen);
            }
            StmtKind::While { cond, body } => {
                fv_expr(cond, &b, out, seen);
                fv_block(body, &b, out, seen);
            }
            StmtKind::Return(opt) => {
                if let Some(e) = opt {
                    fv_expr(e, &b, out, seen);
                }
            }
            // Lifted into `Program::functions` before compiling.
            StmtKind::DefDecl(_) | StmtKind::TypeDecl(_) => {}
        }
    }
}

/// Free-variable scan of an expression. Nested lambdas / match arms /
/// comprehension generators introduce their own bound names.
fn fv_expr(e: &Expr, bound: &HashSet<String>, out: &mut Vec<String>, seen: &mut HashSet<String>) {
    match e {
        Expr::NamedArg { value, .. } => fv_expr(value, bound, out, seen),
        Expr::Var(name) => fv_note(name, bound, out, seen),
        // The target is read as well as written, so walking it as an ordinary
        // expression notes the same name `StmtKind::Assign` notes by hand.
        Expr::CompoundAssign { target, value, .. } => {
            fv_expr(target, bound, out, seen);
            fv_expr(value, bound, out, seen);
        }
        Expr::Try {
            body,
            catches,
            finalizer,
        } => {
            fv_block(body, bound, out, seen);
            for a in catches {
                // The caught exception's binding is local to its arm.
                let mut b = bound.clone();
                fv_pattern(&a.pat, bound, out, seen);
                pattern_binds(&a.pat, &mut b);
                if let Some(g) = &a.guard {
                    fv_expr(g, &b, out, seen);
                }
                fv_block(&a.body, &b, out, seen);
            }
            if let Some(f) = finalizer {
                fv_block(f, bound, out, seen);
            }
        }
        Expr::Throw { value, .. } => fv_expr(value, bound, out, seen),
        Expr::Unary { rhs, .. } => fv_expr(rhs, bound, out, seen),
        Expr::Binary { lhs, rhs, .. } => {
            fv_expr(lhs, bound, out, seen);
            fv_expr(rhs, bound, out, seen);
        }
        Expr::Println { arg, .. } => {
            if let Some(a) = arg {
                fv_expr(a, bound, out, seen);
            }
        }
        Expr::Call { name, args, .. } => {
            // The callee may be a captured function value (`f(x)` where `f` is an
            // enclosing binding). Noting a real `def`/builtin name too is harmless
            // — it is filtered out unless it is an enclosing frame slot.
            fv_note(name, bound, out, seen);
            for a in args {
                fv_expr(a, bound, out, seen);
            }
        }
        Expr::Method { recv, args, .. } => {
            fv_expr(recv, bound, out, seen);
            for a in args {
                fv_expr(a, bound, out, seen);
            }
        }
        Expr::New { args, .. } => {
            for a in args {
                fv_expr(a, bound, out, seen);
            }
        }
        Expr::Copy { recv, updates, .. } => {
            fv_expr(recv, bound, out, seen);
            for (_, val) in updates {
                fv_expr(val, bound, out, seen);
            }
        }
        Expr::If { cond, then, els } => {
            fv_expr(cond, bound, out, seen);
            fv_expr(then, bound, out, seen);
            if let Some(e) = els {
                fv_expr(e, bound, out, seen);
            }
        }
        Expr::Block(stmts) => fv_block(stmts, bound, out, seen),
        Expr::Match { scrut, arms } => {
            fv_expr(scrut, bound, out, seen);
            for arm in arms {
                let mut b = bound.clone();
                fv_pattern(&arm.pat, bound, out, seen);
                pattern_binds(&arm.pat, &mut b);
                if let Some(g) = &arm.guard {
                    fv_expr(g, &b, out, seen);
                }
                fv_block(&arm.body, &b, out, seen);
            }
        }
        Expr::Format { value, .. } => fv_expr(value, bound, out, seen),
        Expr::ForYield { enums, body } | Expr::ForEach { enums, body } => {
            let mut b = bound.clone();
            for en in enums {
                match en {
                    ForEnum::Gen {
                        name,
                        start,
                        end,
                        step,
                        ..
                    } => {
                        fv_expr(start, &b, out, seen);
                        fv_expr(end, &b, out, seen);
                        // The `by` step is evaluated in the *enclosing* scope,
                        // before the loop variable is bound.
                        if let Some(s) = step {
                            fv_expr(s, &b, out, seen);
                        }
                        b.insert(name.clone());
                    }
                    ForEnum::GenColl { pat, coll, .. } => {
                        fv_expr(coll, &b, out, seen);
                        fv_pattern(pat, &b, out, seen);
                        pattern_binds(pat, &mut b);
                    }
                    ForEnum::Guard(g) => fv_expr(g, &b, out, seen),
                    // The definition's expression is evaluated with everything
                    // to its LEFT in scope; the name it binds joins for the rest.
                    ForEnum::Val { name, value } => {
                        fv_expr(value, &b, out, seen);
                        b.insert(name.clone());
                    }
                    ForEnum::ValPat { pat, value } => {
                        fv_expr(value, &b, out, seen);
                        fv_pattern(pat, &b, out, seen);
                        pattern_binds(pat, &mut b);
                    }
                }
            }
            fv_expr(body, &b, out, seen);
        }
        Expr::Lambda { params, body, .. } => {
            let mut b = bound.clone();
            for p in params {
                b.insert(p.clone());
            }
            fv_expr(body, &b, out, seen);
        }
        Expr::Tuple(elems) | Expr::Collection { elems, .. } => {
            for el in elems {
                fv_expr(el, bound, out, seen);
            }
        }
        Expr::Int(_)
        | Expr::Long(_)
        | Expr::Float(_)
        | Expr::Float32(_)
        | Expr::Str(_)
        | Expr::Char(_)
        | Expr::Bool(_)
        | Expr::Null
        | Expr::MainArg { .. }
        | Expr::MainArgv
        | Expr::Placeholder => {}
    }
}

/// The names a pattern READS: a value used as an extractor (`case p(a)` with
/// `val p = "…".r`) or as a stable identifier, which a lambda containing the
/// pattern has to capture like any other free name. Names that turn out to be
/// types or globals are dropped by the caller, which keeps only frame locals.
fn fv_pattern(
    p: &Pattern,
    bound: &HashSet<String>,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    match p {
        Pattern::Constructor { name, elems } => {
            fv_note(name, bound, out, seen);
            for e in elems {
                fv_pattern(e, bound, out, seen);
            }
        }
        Pattern::Stable(name) => fv_note(name, bound, out, seen),
        Pattern::Tuple(elems) | Pattern::Alt(elems) => {
            for e in elems {
                fv_pattern(e, bound, out, seen);
            }
        }
        Pattern::At { pat, .. } => fv_pattern(pat, bound, out, seen),
        Pattern::Cons(h, t) => {
            fv_pattern(h, bound, out, seen);
            fv_pattern(t, bound, out, seen);
        }
        _ => {}
    }
}

/// The entry-body names a top-level lambda must capture BY VALUE.
///
/// The entry body compiles flat: every binding in it, however deeply nested,
/// is one program global, and a top-level lambda reads its free names live
/// when it runs. That is right for the body's own fields, and wrong for a
/// binding a block, loop or `for` introduces — Scala makes a fresh `val` per
/// evaluation, so `for (i <- 1 to 3) fs ::= (() => i)` keeps `3, 2, 1` where a
/// live read answers the loop variable's final value for every closure.
///
/// The names returned are those bound only immutably (a non-lazy `val`, a
/// pattern `val`, a `for` generator or value definition, a `match`/`catch`
/// pattern) and only below the body's own statement list. A name the body also
/// binds at its top level, as a `var` or as a `lazy val`, keeps the live read:
/// a field may be read before its initializer runs, and a `var` is shared.
fn entry_value_captures(main: &[Stmt]) -> HashSet<String> {
    #[derive(Default)]
    struct Seen {
        nested: HashSet<String>,
        live: HashSet<String>,
    }
    fn note_pattern(p: &Pattern, seen: &mut Seen) {
        pattern_binds(p, &mut seen.nested);
    }
    // Statement-level bindings only; every expression below is reached by the
    // `expr_any` walk in the caller, which hands each nested block back here.
    fn note_stmts(stmts: &[Stmt], nested: bool, seen: &mut Seen) {
        for s in stmts {
            match &s.kind {
                StmtKind::Local {
                    is_val,
                    is_lazy,
                    name,
                    ..
                } => {
                    if nested && *is_val && !*is_lazy {
                        seen.nested.insert(name.clone());
                    } else {
                        seen.live.insert(name.clone());
                    }
                }
                StmtKind::Destructure { pat, .. } => {
                    if nested {
                        note_pattern(pat, seen);
                    } else {
                        pattern_binds(pat, &mut seen.live);
                    }
                }
                StmtKind::If { then, els, .. } => {
                    note_stmts(then, true, seen);
                    note_stmts(els, true, seen);
                }
                StmtKind::While { body, .. } => note_stmts(body, true, seen),
                _ => {}
            }
        }
    }
    let seen = std::cell::RefCell::new(Seen::default());
    note_stmts(main, false, &mut seen.borrow_mut());
    body_any(main, &|e| {
        let mut seen = seen.borrow_mut();
        match e {
            Expr::Block(stmts) => note_stmts(stmts, true, &mut seen),
            Expr::Match { arms, .. } => {
                for a in arms {
                    note_pattern(&a.pat, &mut seen);
                    note_stmts(&a.body, true, &mut seen);
                }
            }
            Expr::Try {
                body,
                catches,
                finalizer,
            } => {
                note_stmts(body, true, &mut seen);
                for a in catches {
                    note_pattern(&a.pat, &mut seen);
                    note_stmts(&a.body, true, &mut seen);
                }
                if let Some(f) = finalizer {
                    note_stmts(f, true, &mut seen);
                }
            }
            Expr::ForYield { enums, .. } | Expr::ForEach { enums, .. } => {
                for en in enums {
                    match en {
                        ForEnum::Gen { name, .. } | ForEnum::Val { name, .. } => {
                            seen.nested.insert(name.clone());
                        }
                        ForEnum::GenColl { pat, .. } | ForEnum::ValPat { pat, .. } => {
                            note_pattern(pat, &mut seen)
                        }
                        ForEnum::Guard(_) => {}
                    }
                }
            }
            _ => {}
        }
        false
    });
    let seen = seen.into_inner();
    seen.nested.difference(&seen.live).cloned().collect()
}

/// Add the names a pattern binds to `bound` (recursing into constructor
/// sub-patterns) so a lambda inside a `match` arm does not capture them.
fn pattern_binds(p: &Pattern, bound: &mut HashSet<String>) {
    match p {
        Pattern::Bind(n) => {
            bound.insert(n.clone());
        }
        Pattern::Typed { name, .. } if name != "_" => {
            bound.insert(name.clone());
        }
        Pattern::Constructor { elems, .. } | Pattern::Tuple(elems) | Pattern::Alt(elems) => {
            for e in elems {
                pattern_binds(e, bound);
            }
        }
        Pattern::At { name, pat } => {
            bound.insert(name.clone());
            pattern_binds(pat, bound);
        }
        Pattern::Cons(h, t) => {
            pattern_binds(h, bound);
            pattern_binds(t, bound);
        }
        Pattern::Rest(Some(n)) => {
            bound.insert(n.clone());
        }
        _ => {}
    }
}

/// The method name Scala looks for when it prefers the `op=` MEMBER over the
/// `l = l op r` expansion (SLS 6.12.4). Only `+=`/`-=` name real collection
/// methods (`Growable`/`Shrinkable`); the rest are here so a program that writes
/// one gets "no such method" naming the operator it wrote.
fn assign_op_method(op: AssignOp) -> &'static str {
    match op {
        AssignOp::Add => "+=",
        AssignOp::Sub => "-=",
        AssignOp::Mul => "*=",
        AssignOp::Div => "/=",
        AssignOp::Mod => "%=",
        AssignOp::Assign => unreachable!("plain assign is not a compound assignment"),
    }
}

/// The binary operator a method name spells, for the five arithmetic operators
/// Scala also exposes as methods (`a.+(b)` is `a + b`). `None` for every other
/// name, including the comparisons, which are not arithmetic.
fn operator_binop(name: &str) -> Option<BinOp> {
    match name {
        "+" => Some(BinOp::Add),
        "-" => Some(BinOp::Sub),
        "*" => Some(BinOp::Mul),
        "/" => Some(BinOp::Div),
        "%" => Some(BinOp::Mod),
        _ => None,
    }
}

/// The binary operator a compound assignment expands to, for the paths that
/// lower `x op= e` as `x op e` rather than through [`compound_op`]. `None` for
/// the plain `=`, which is not a compound assignment at all.
/// The method a user class declares to take over an infix operator
/// (`def +(o: V)`), or `""` for an operator a class cannot redefine here.
fn user_operator_name(op: BinOp) -> &'static str {
    match op {
        BinOp::Add => "+",
        BinOp::Sub => "-",
        BinOp::Mul => "*",
        BinOp::Div => "/",
        BinOp::Mod => "%",
        BinOp::Lt => "<",
        BinOp::Gt => ">",
        BinOp::Le => "<=",
        BinOp::Ge => ">=",
        _ => "",
    }
}

fn compound_binop(op: AssignOp) -> Option<BinOp> {
    match op {
        AssignOp::Add => Some(BinOp::Add),
        AssignOp::Sub => Some(BinOp::Sub),
        AssignOp::Mul => Some(BinOp::Mul),
        AssignOp::Div => Some(BinOp::Div),
        AssignOp::Mod => Some(BinOp::Mod),
        AssignOp::Assign => None,
    }
}

fn compound_op(op: AssignOp) -> Op {
    match op {
        AssignOp::Add => Op::Add,
        AssignOp::Sub => Op::Sub,
        AssignOp::Mul => Op::Mul,
        AssignOp::Div => unreachable!("`/=` routed through the SDIV builtin"),
        AssignOp::Mod => Op::Mod,
        AssignOp::Assign => unreachable!("plain assign never lowers through compound_op"),
    }
}

/// Whether `e` is the package path `path` (`java.util.stream`).
fn is_package_path(e: &Expr, path: &[&str]) -> bool {
    let mut segs = Vec::new();
    let mut cur = e;
    while let Expr::Method {
        recv, name, args, ..
    } = cur
    {
        if !args.is_empty() {
            return false;
        }
        segs.push(name.as_str());
        cur = recv;
    }
    let Expr::Var(root) = cur else {
        return false;
    };
    segs.push(root.as_str());
    segs.reverse();
    segs == path
}

/// Unify the type `pattern` (mentioning the type variables `vars`) with the
/// concrete type `ty`, binding each variable once: `Show[List[A]]` against
/// `Show[List[Int]]` binds `A = Int`. Both are compared as text, head and
/// arguments, after [`normalize_type`].
fn unify_type(pattern: &str, ty: &str, vars: &[String], subst: &mut Vec<(String, String)>) -> bool {
    let (p, t) = (pattern.trim(), ty.trim());
    if vars.iter().any(|v| v == p) {
        return match subst.iter().find(|(v, _)| v == p) {
            Some((_, bound)) => bound == t,
            None => {
                subst.push((p.to_string(), t.to_string()));
                true
            }
        };
    }
    let split = |s: &str| -> (String, Vec<String>) {
        // A tuple type `(A, B)` is `Tuple` of its components.
        if let Some(inner) = s.strip_prefix('(').and_then(|r| r.strip_suffix(')')) {
            return (
                "(".to_string(),
                split_type_args(inner)
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            );
        }
        match s.split_once('[') {
            Some((head, rest)) => (
                head.trim().to_string(),
                split_type_args(rest.strip_suffix(']').unwrap_or(rest))
                    .into_iter()
                    .map(str::to_string)
                    .collect(),
            ),
            None => (s.to_string(), Vec::new()),
        }
    };
    let ((ph, pa), (mut th, mut ta)) = (split(p), split(t));
    // `F[A]` against `State[Int, String]` binds `F` to the constructor its
    // leading arguments make, `State[Int]`.
    if !pa.is_empty() && pa.len() < ta.len() && vars.contains(&ph) && th != "(" {
        let fixed: Vec<String> = ta.drain(..ta.len() - pa.len()).collect();
        th = format!("{th}[{}]", fixed.join(","));
    }
    // `F[A]` against `List[Int]` binds the constructor: `F` is `List`.
    let head = pa.is_empty() == ta.is_empty()
        && (ph == th || (!pa.is_empty() && unify_type(&ph, &th, vars, subst)));
    head && pa.len() == ta.len()
        && pa
            .iter()
            .zip(&ta)
            .all(|(a, b)| unify_type(a, b, vars, subst))
}

/// `Range.Long(a, b, s)` / `Range.Long.inclusive(a, b, s)` and the `BigInt`
/// forms, as the `until`/`to` … `by` expression over that element type: a
/// `Long` operand is converted with `toLong`, so `Range.Long(1, 10, 3)` is
/// `NumericRange 1 until 10 by 3` as Scala's widening makes it.
fn numeric_range_factory(recv: &Expr, name: &str, args: &[Expr], line: u32) -> Option<Expr> {
    let (elem, inclusive) = match (recv, name) {
        (Expr::Var(r), "Long" | "BigInt") if r == "Range" => (name, false),
        (
            Expr::Method {
                recv: r,
                name: elem,
                args: none,
                ..
            },
            "apply" | "inclusive",
        ) if none.is_empty() && matches!(r.as_ref(), Expr::Var(v) if v == "Range") => {
            if elem != "Long" && elem != "BigInt" {
                return None;
            }
            (elem.as_str(), name == "inclusive")
        }
        _ => return None,
    };
    let [a, b, s] = args else { return None };
    let conv = |e: &Expr| {
        if elem == "Long" {
            Expr::Method {
                recv: Box::new(e.clone()),
                name: "toLong".to_string(),
                args: Vec::new(),
                line,
            }
        } else {
            e.clone()
        }
    };
    let m = |recv: Expr, name: &str, arg: Expr| Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args: vec![arg],
        line,
    };
    let prep = if inclusive { "to" } else { "until" };
    Some(m(m(conv(a), prep, conv(b)), "by", conv(s)))
}

/// `e` with every read of the parameter `p` replaced by `lit`, through the
/// expression shapes a lambda body's type is read from (operators, method
/// calls, tuples, conditionals). A read inside any other shape is left as it
/// is, and the unbound name then stops the type naming rather than guessing.
fn subst_param(e: &Expr, p: &str, lit: &Expr) -> Expr {
    let s = |x: &Expr| Box::new(subst_param(x, p, lit));
    match e {
        Expr::Var(v) if v == p => lit.clone(),
        Expr::Unary { op, rhs } => Expr::Unary {
            op: *op,
            rhs: s(rhs),
        },
        Expr::Binary { op, lhs, rhs } => Expr::Binary {
            op: *op,
            lhs: s(lhs),
            rhs: s(rhs),
        },
        Expr::Method {
            recv,
            name,
            args,
            line,
        } => Expr::Method {
            recv: s(recv),
            name: name.clone(),
            args: args.iter().map(|a| subst_param(a, p, lit)).collect(),
            line: *line,
        },
        Expr::Tuple(xs) => Expr::Tuple(xs.iter().map(|a| subst_param(a, p, lit)).collect()),
        other => other.clone(),
    }
}

/// A literal of the simple value type `ty`, standing for a parameter of that
/// type while a lambda body is typed (see [`subst_param`]).
fn type_witness(ty: &str) -> Option<Expr> {
    Some(match ty {
        "Int" => Expr::Int(0),
        "Long" => Expr::Long(0),
        "Double" => Expr::Float(0.0),
        "String" => Expr::Str(String::new()),
        "Boolean" => Expr::Bool(false),
        "Char" => Expr::Char('a'),
        _ => return None,
    })
}

/// The instance the conditional given `cg` builds from `args`.
fn given_instance(cg: &CondGiven, args: Vec<Expr>, line: u32) -> Expr {
    let name = cg.name.clone();
    match name.split_once('.') {
        Some((owner, m)) if cg.is_def => Expr::Method {
            recv: Box::new(Expr::Var(owner.to_string())),
            name: m.to_string(),
            args,
            line,
        },
        _ if cg.is_def => Expr::Call { name, args, line },
        _ => Expr::New { name, args, line },
    }
}

/// The expression that reads an implicit-scope entry: a bare binding (`intM`),
/// or an object member qualified by its object (`Monoid.intM`), which is a
/// paren-less selection on the singleton.
fn implicit_ref(name: &str, line: u32) -> Expr {
    match name.split_once('.') {
        Some((obj, member)) => Expr::Method {
            recv: Box::new(Expr::Var(obj.to_string())),
            name: member.to_string(),
            args: Vec::new(),
            line,
        },
        None => Expr::Var(name.to_string()),
    }
}
