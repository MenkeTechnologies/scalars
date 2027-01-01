//! Lexical scoping: unique renaming of `def`s and shadowed bindings, plus
//! lambda lifting.
//!
//! Scala scopes a definition to the block that writes it. The compiler behind
//! this pass has no block scopes at all — it resolves a `def` against a FLAT
//! function namespace ([`Program::functions`]) and a value against one flat
//! per-frame slot table keyed by name (or, at the top level, one namespace of
//! program globals). Two definitions of one name therefore land on one storage
//! location, and the inner one silently overwrites the outer. This pass sits
//! between the parser and the compiler and makes each definition its own name
//! before the compiler ever sees them.
//!
//! 1. **Unique renaming.** The AST is walked with a scope stack.
//!
//!    *`def`s.* Each block pre-binds its own [`StmtKind::DefDecl`]s (so
//!    mutually recursive local `def`s and forward references inside one block
//!    resolve, as Scala's block scoping requires), and every `Var`/`Call`
//!    reference is rewritten to the globally unique name of whichever `def` it
//!    actually resolves to. Hoisting them all into one table keyed by the source
//!    name would drop every definition but the first.
//!
//!    *Values.* A `val`/`var`/pattern binder/generator that shadows a binding
//!    an enclosing scope already holds is alpha-renamed the same way, and every
//!    read of it is rewritten to match — see `Resolver::shadow_rename`. Left
//!    sharing one name, the inner declaration wrote to the outer binding's
//!    storage and the outer value did not survive the block:
//!    `val a = 5; { val a = 100; println(a) }; println(a)` answered `100` twice
//!    where Scala answers `100` then `5`.
//!
//!    The first claimant of a name keeps it verbatim, so a program that shadows
//!    nothing compiles to exactly the bytecode it did before.
//!
//! 2. **Lambda lifting.** A hoisted `def` loses access to the enclosing call
//!    frame, so any enclosing local it reads becomes an extra trailing
//!    parameter and every call site passes it. Capture sets propagate through
//!    calls to a fixpoint (a local `def` that calls a sibling capturing `k`
//!    must itself thread `k`). Captured values are read at each call, which
//!    matches Scala for the `val`s and parameters that make up the common case.
//!    A capture the body ASSIGNS (directly or through a `def` it calls) is
//!    passed by reference instead — the enclosing binding's heap cell, marked
//!    `$ref(n)` at the call site — so the write reaches the enclosing frame.
//!
//! Class/object member `def`s are untouched: they already have their own
//! `Class$method` namespace and an explicit `this`. A class BODY's `val`s are
//! its field declarations rather than locals, and are excluded from renaming
//! for that reason — see `Resolver::walk_block_in`.

use crate::ast::*;
use std::collections::{HashMap, HashSet};

/// Resolve block-local `def`s in `prog`: rename to unique global names, lift
/// captures into parameters, and hoist into [`Program::functions`].
pub fn resolve(prog: &mut Program) -> Result<(), String> {
    let mut r = Resolver::new(prog);
    r.walk_program(prog)?;
    r.fixpoint()?;
    let (lifted, taken) = r.finish();
    if lifted.is_empty() {
        return Ok(());
    }
    // Final naming happens only now: a lifted `def` may keep its source name
    // (leaving a collision-free program's bytecode untouched) only once every
    // value binding in the program is known, because the compiler resolves a
    // bare name against one flat table of `def`s *and* globals.
    let mut taken = taken;
    let mut sigs: HashMap<String, Sig> = HashMap::new();
    let mut funcs = Vec::with_capacity(lifted.len());
    for l in lifted {
        let name = unique_name(&l.base, &mut taken);
        sigs.insert(
            l.tag.clone(),
            Sig {
                name: name.clone(),
                params: l
                    .params
                    .iter()
                    .zip(&l.sig)
                    .filter(|(_, s)| !s.implicit_clause)
                    .map(|(p, _)| p.clone())
                    .collect(),
                captures: l.captures.clone(),
                refs: l.refs.clone(),
            },
        );
        funcs.push(l.into_func(name));
    }
    prog.functions.extend(funcs);
    // Call sites learn their final callee name and extra capture arguments only
    // here, so the rewrite is a second walk over the whole tree.
    pass_calls(prog, &sigs);
    Ok(())
}

/// `base`, or `base$1`, `base$2`, … — the first spelling not already `taken`.
/// `$` is the Scala spec's reserved character for synthesized names.
fn unique_name(base: &str, taken: &mut HashSet<String>) -> String {
    if taken.insert(base.to_string()) {
        return base.to_string();
    }
    for n in 1u32.. {
        let cand = format!("{base}${n}");
        if taken.insert(cand.clone()) {
            return cand;
        }
    }
    unreachable!("u32 exhausted while uniquing a def name")
}

/// What a name resolves to in the scope stack.
enum Binding {
    /// A `val`/`var`/parameter/pattern/generator binding, under the name it
    /// COMPILES to. That is the source name for all but a shadowing binding,
    /// which is alpha-renamed — see [`Resolver::shadow_rename`]. The scope map
    /// is keyed by the SOURCE name, so a lookup still finds the innermost
    /// binding written; the payload is what the declaration and every read of
    /// it are rewritten to.
    Value(String),
    /// A `def`, under its globally unique name.
    Fun(String),
}

struct Scope {
    /// The call frame this scope belongs to. Frame 0 is the top level, where
    /// bindings are program globals and therefore never captured.
    frame: u32,
    names: HashMap<String, Binding>,
    /// The givens it declares, `(source name, type)`: a parameter clause's, or
    /// a block's so far.
    givens: Vec<(String, String)>,
}

/// One hoisted block-local `def`.
struct Lifted {
    /// A placeholder that stands in for this `def` while the tree is walked;
    /// unique by construction, so references can be rewritten by name before the
    /// final (possibly unmangled) name is known.
    tag: String,
    /// The name written in the source.
    base: String,
    /// Declared parameters (captures are appended by [`Lifted::into_func`]).
    params: Vec<String>,
    /// The declared parameters' [`ParamSig`]s, carried through the lift so a
    /// nested `def` keeps its defaults / varargs / by-name parameters.
    sig: Vec<ParamSig>,
    /// The declared return type, carried through the lift so a hoisted nested
    /// `def` keeps the annotation its call sites' width analysis reads.
    ret_ty: Option<String>,
    /// The `def`'s own type-parameter names, carried through the lift because
    /// implicit resolution substitutes them at every call site.
    type_params: Vec<String>,
    body: Vec<Stmt>,
    /// Enclosing-frame locals the body reads, in discovery order.
    captures: Vec<String>,
    /// Index into [`Resolver::scopes`] of this `def`'s frame-root scope while it
    /// is being walked — the boundary that decides whether a name is a capture.
    scope_base: usize,
    /// Names the body assigns to. A capture among them travels BY REFERENCE —
    /// see [`Self::refs`].
    assigns: HashSet<String>,
    /// The captures that travel as the enclosing binding's heap cell rather
    /// than its value: the ones this body assigns, and the ones it passes on
    /// to a `def` that does. Computed by [`Resolver::fixpoint`].
    refs: HashSet<String>,
}

impl Lifted {
    fn into_func(mut self, name: String) -> Func {
        // The captures become trailing parameters with no default, and
        // `Func::captured` records how many so a call site can tell them apart
        // from the ones the user wrote. A by-reference one is marked so the
        // body reads and writes it through its cell.
        let captured = self.captures.len();
        let refs: Vec<bool> = self
            .captures
            .iter()
            .map(|c| self.refs.contains(c))
            .collect();
        self.params.extend(self.captures);
        self.sig.resize(self.params.len(), ParamSig::default());
        let first = self.params.len() - captured;
        for (sig, by_ref) in self.sig[first..].iter_mut().zip(refs) {
            sig.by_ref = by_ref;
        }
        Func {
            name,
            params: self.params,
            sig: self.sig,
            type_params: self.type_params,
            ret_ty: self.ret_ty,
            captured,
            body: self.body,
            is_abstract: false,
        }
    }
}

/// A call recorded during the walk, replayed by the capture fixpoint.
struct Edge {
    /// The lifted `def` containing the call, or `None` for a call from `main` /
    /// a top-level `def` / a class member (frames that are not themselves
    /// lifted, so they can pass any capture directly).
    caller: Option<usize>,
    callee: usize,
    /// Names bound in the caller's own frame at the call site — the captures it
    /// can supply without capturing them itself.
    visible: HashSet<String>,
}

/// The final shape of a lifted `def`, for the call-site rewrite.
struct Sig {
    name: String,
    /// The parameters a call writes, those of an implicit clause left out.
    params: Vec<String>,
    captures: Vec<String>,
    /// The subset of `captures` passed by reference (see [`Lifted::refs`]).
    refs: HashSet<String>,
}

impl Sig {
    /// The trailing argument that supplies capture `c`: its value, or for a
    /// by-reference capture the `$ref(c)` marker that passes its cell.
    fn capture_arg(&self, c: &str) -> Expr {
        let var = Expr::Var(c.to_string());
        if self.refs.contains(c) {
            Expr::Collection {
                targs: Vec::new(),
                ctor: REF_CAPTURE.to_string(),
                elems: vec![var],
            }
        } else {
            var
        }
    }
}

struct Resolver {
    scopes: Vec<Scope>,
    /// Scope index where each open frame begins; `frames[0]` is the top level.
    frames: Vec<usize>,
    /// Every binding declared `val`, by its RENAMED name. A compound assignment
    /// through one of these is a growable member call, never a rebinding — see
    /// the `StmtKind::Assign` arm of [`Lifter::walk_stmt`].
    immutable: HashSet<String>,
    /// Names a lifted `def` may not take: existing `def`s, class/object names,
    /// and (accumulated during the walk) every value binding, since the compiler
    /// resolves a bare name against one flat table covering all of them.
    taken: HashSet<String>,
    lifted: Vec<Lifted>,
    /// Placeholder tag → index into `lifted`.
    lifted_idx: HashMap<String, usize>,
    /// Lifted `def`s currently being walked, outermost first.
    lift_stack: Vec<usize>,
    edges: Vec<Edge>,
    next_frame: u32,
}

impl Resolver {
    fn new(prog: &Program) -> Self {
        let mut taken: HashSet<String> = prog.functions.iter().map(|f| f.name.clone()).collect();
        // A lifted `def` must not collide with a class/object name either: the
        // compiler resolves `Foo(...)` as a companion `apply` before a call.
        taken.extend(prog.classes.iter().map(|c| c.name.clone()));
        taken.extend(
            prog.classes
                .iter()
                .flat_map(|c| c.field_names.iter().cloned()),
        );
        taken.extend(prog.objects.iter().map(|o| o.name.clone()));
        let global = Scope {
            frame: 0,
            names: prog
                .functions
                .iter()
                .map(|f| (f.name.clone(), Binding::Fun(f.name.clone())))
                .collect(),
            givens: Vec::new(),
        };
        Resolver {
            scopes: vec![global],
            frames: vec![0],
            immutable: HashSet::new(),
            taken,
            lifted: Vec::new(),
            lifted_idx: HashMap::new(),
            lift_stack: Vec::new(),
            edges: Vec::new(),
            next_frame: 0,
        }
    }

    fn finish(self) -> (Vec<Lifted>, HashSet<String>) {
        (self.lifted, self.taken)
    }

    // ── scope plumbing ──────────────────────────────────────────────────────

    fn push_scope(&mut self) {
        let frame = self.scopes.last().map(|s| s.frame).unwrap_or(0);
        self.scopes.push(Scope {
            frame,
            names: HashMap::new(),
            givens: Vec::new(),
        });
    }

    /// Open a new call frame (a `def`/method/lambda body) whose root scope binds
    /// `names` as values.
    fn push_frame<I: IntoIterator<Item = String>>(&mut self, names: I) {
        self.next_frame += 1;
        let frame = self.next_frame;
        // A parameter is never renamed. It occupies slot `i` of a FRESH frame,
        // so it cannot collide with anything outside that frame, and a binding
        // it shadows is unreachable from the body by construction.
        let names: HashMap<String, Binding> = names
            .into_iter()
            .map(|n| {
                self.taken.insert(n.clone());
                (n.clone(), Binding::Value(n))
            })
            .collect();
        self.frames.push(self.scopes.len());
        self.scopes.push(Scope {
            frame,
            names,
            givens: Vec::new(),
        });
    }

    /// Record the given a [`crate::parser::GIVEN_MARK`] statement declares in
    /// this block.
    fn note_given(&mut self, s: &Stmt) {
        if let StmtKind::Expr(Expr::Call { name, args, .. }) = &s.kind {
            if let (crate::parser::GIVEN_MARK, [Expr::Var(n), Expr::Str(ty)]) =
                (name.as_str(), args.as_slice())
            {
                if let Some(scope) = self.scopes.last_mut() {
                    scope.givens.push((n.clone(), ty.clone()));
                }
            }
        }
    }

    /// Record the `using` parameters of the frame just opened.
    fn note_using(&mut self, params: &[String], sig: &[ParamSig]) {
        let using = params.iter().zip(sig).filter(|(_, s)| s.implicit_clause);
        let givens = using.filter_map(|(p, s)| Some((p.clone(), s.ty.clone()?)));
        if let Some(scope) = self.scopes.last_mut() {
            scope.givens.extend(givens);
        }
    }

    fn pop_scope(&mut self) {
        self.scopes.pop();
    }

    fn pop_frame(&mut self) {
        self.frames.pop();
        self.scopes.pop();
    }

    /// Bind `name` as a value in the innermost scope and answer the name it
    /// COMPILES to — `name` itself, or an alpha-renamed spelling when it
    /// shadows a binding the compiler would otherwise hand it the same storage
    /// as. The caller must write the answer back into the AST node that
    /// declares it; every later read resolves through [`Resolver::lookup`],
    /// which answers the same spelling.
    fn bind_value(&mut self, name: &str) -> String {
        let unique = self.shadow_rename(name);
        self.taken.insert(unique.clone());
        if let Some(s) = self.scopes.last_mut() {
            s.names
                .insert(name.to_string(), Binding::Value(unique.clone()));
        }
        unique
    }

    /// The name a value binding of `name` declared right here must compile to.
    ///
    /// [`crate::compiler::Compiler::declare_place`] keys storage by NAME within
    /// a frame: a second declaration of a name the frame already holds returns
    /// the FIRST one's slot, and at the top level both are the same program
    /// global. Scala instead scopes a binding to its block, so an inner
    /// declaration shadows an outer one and the outer value is intact after the
    /// block. Sharing the storage makes the inner write land on the outer
    /// binding — `val a = 5; { val a = 100; println(a) }; println(a)` answered
    /// `100` twice where Scala answers `100` then `5`.
    ///
    /// A fresh name is the whole fix, and it is minted only where an enclosing
    /// scope already binds the name, so a program that shadows nothing compiles
    /// to exactly the bytecode it did before.
    ///
    /// The enclosing binding's FRAME does not narrow that. A frame's slot table
    /// is flat over the whole frame, so a declaration inside a nested block
    /// keeps its name reachable for the rest of the frame and captures every
    /// later read of that name, whatever the read was meant to resolve to:
    ///
    /// * an outer binding in the same frame — one slot under one name;
    /// * an enclosing frame's local, which this frame reads as an upvalue bound
    ///   into its own slot table under its own name;
    /// * a class FIELD, which a method reads bare as `this.field` only while
    ///   nothing local claims the name;
    /// * even a top-level GLOBAL, which lives in its own namespace but loses to
    ///   the slot regardless, because
    ///   [`crate::compiler::Compiler::var_ref`] answers `scope.slots` before it
    ///   looks at globals. Excluding this case is what left
    ///   `val a = 5; List(1,2).foreach { x => { val a = x * 10; println(a) }; println(a) }`
    ///   answering the inner value for both reads.
    fn shadow_rename(&mut self, name: &str) -> String {
        let enclosing = self.scopes[..self.scopes.len().saturating_sub(1)]
            .iter()
            .rev()
            .any(|s| matches!(s.names.get(name), Some(Binding::Value(_))));
        if enclosing {
            unique_name(name, &mut self.taken)
        } else {
            name.to_string()
        }
    }

    /// Names bound as values in the innermost open frame — what a call site in
    /// that frame can hand to a callee without capturing anything itself.
    /// Spelled as they COMPILE, which is how a capture is recorded.
    fn visible_in_frame(&self) -> HashSet<String> {
        let base = *self.frames.last().unwrap_or(&0);
        let mut out = HashSet::new();
        for s in &self.scopes[base..] {
            for b in s.names.values() {
                if let Binding::Value(n) = b {
                    out.insert(n.clone());
                }
            }
        }
        out
    }

    /// Resolve `name` to the name it COMPILES to: a `def` hit yields its unique
    /// global name, and a value hit the (possibly alpha-renamed) spelling of
    /// whichever binding is innermost. Every reference site writes the answer
    /// back, which is what makes a shadowed binding's reads follow the rename.
    ///
    /// A value hit also records a capture on every lifted `def` whose frame the
    /// binding sits outside of.
    fn lookup(&mut self, name: &str) -> Option<String> {
        let mut found = None;
        for (i, s) in self.scopes.iter().enumerate().rev() {
            if s.names.contains_key(name) {
                found = Some(i);
                break;
            }
        }
        let idx = found?;
        let bound = match self.scopes[idx].names.get(name) {
            Some(Binding::Fun(g)) => return Some(g.clone()),
            Some(Binding::Value(v)) => v.clone(),
            None => return None,
        };
        // A top-level (frame 0) binding is a program global — reachable from any
        // subroutine, so it is never threaded as a parameter.
        if self.scopes[idx].frame != 0 {
            for li in 0..self.lift_stack.len() {
                let l = self.lift_stack[li];
                if idx < self.lifted[l].scope_base
                    && !self.lifted[l].params.contains(&bound)
                    && !self.lifted[l].captures.contains(&bound)
                {
                    self.lifted[l].captures.push(bound.clone());
                }
            }
        }
        Some(bound)
    }

    /// Bind every name `p` introduces and rewrite it in place to the name it
    /// compiles to. A pattern binder is a declaration like any other, so
    /// `case Some(a) =>` inside a block that already binds `a` has to rename
    /// exactly as `val a` would.
    ///
    /// Only binders are touched. `Pattern::Stable` is a REFERENCE to a
    /// singleton (`case None =>`) and `Pattern::Constructor`'s `name` is the
    /// extractor's; neither is bound here, and neither may be rewritten.
    fn rebind_pattern(&mut self, p: &mut Pattern) {
        match p {
            Pattern::Bind(n) => *n = self.bind_value(&n.clone()),
            Pattern::Typed { name, .. } => {
                if name != "_" {
                    *name = self.bind_value(&name.clone());
                }
            }
            Pattern::Constructor { elems, .. } | Pattern::Tuple(elems) | Pattern::Alt(elems) => {
                for e in elems {
                    self.rebind_pattern(e);
                }
            }
            Pattern::At { name, pat } => {
                *name = self.bind_value(&name.clone());
                self.rebind_pattern(pat);
            }
            Pattern::Cons(h, t) => {
                self.rebind_pattern(h);
                self.rebind_pattern(t);
            }
            Pattern::Rest(Some(n)) => *n = self.bind_value(&n.clone()),
            Pattern::Wildcard | Pattern::Literal(_) | Pattern::Stable(_) | Pattern::Rest(None) => {}
        }
    }

    /// Record a call from the innermost lifted `def` (if any) to `callee`.
    fn note_call(&mut self, callee: &str) {
        if let Some(&ci) = self.lifted_idx.get(callee) {
            let caller = self.lift_stack.last().copied();
            let visible = self.visible_in_frame();
            self.edges.push(Edge {
                caller,
                callee: ci,
                visible,
            });
        }
    }

    /// A unique placeholder standing in for a block-local `def` until every
    /// value binding is known and a final name can be picked.
    fn tag(&self) -> String {
        format!("$lift{}", self.lifted.len())
    }

    // ── the walk ────────────────────────────────────────────────────────────

    fn walk_program(&mut self, prog: &mut Program) -> Result<(), String> {
        // `main` runs in the top-level frame, where every binding is a global.
        self.walk_block(&mut prog.main)?;
        for f in &mut prog.functions {
            let params = f.params.clone();
            self.push_frame(params);
            self.note_using(&f.params, &f.sig);
            self.walk_block(&mut f.body)?;
            self.pop_frame();
        }
        for c in &mut prog.classes {
            // Only a by-reference capture can be rebound; `buf ++= xs` through
            // any other is the member call.
            self.immutable.extend(
                c.captures
                    .iter()
                    .filter(|c| !c.by_ref)
                    .map(|c| c.name.clone()),
            );
            // A class member sees `this` plus every instance field; the compiler
            // lowers a bare field name to `this.field`, so a lifted `def` that
            // captures one receives that read as its argument.
            self.push_frame(c.field_names.clone());
            self.walk_block_in(&mut c.body, false)?;
            self.pop_frame();
            for m in &mut c.methods {
                let names: Vec<String> = std::iter::once("this".to_string())
                    .chain(m.params.iter().cloned())
                    .chain(c.field_names.iter().cloned())
                    .collect();
                self.push_frame(names);
                self.note_using(&m.params, &m.sig);
                self.walk_block(&mut m.body)?;
                self.pop_frame();
            }
        }
        for o in &mut prog.objects {
            self.walk_block(&mut o.body)?;
            for m in &mut o.methods {
                self.push_frame(m.params.clone());
                self.note_using(&m.params, &m.sig);
                self.walk_block(&mut m.body)?;
                self.pop_frame();
            }
        }
        Ok(())
    }

    /// Walk a statement list as one lexical block: pre-bind its `def`s (so they
    /// see each other), walk each statement in order, then drop the `def`
    /// statements (they now live in the lifted table).
    fn walk_block(&mut self, stmts: &mut Vec<Stmt>) -> Result<(), String> {
        self.walk_block_in(stmts, true)
    }

    /// [`Resolver::walk_block`], with control over whether the statements get a
    /// scope of their own.
    ///
    /// A CLASS BODY passes `false`, because its `val`/`var` statements are not
    /// locals that shadow the frame — they ARE the frame's field declarations,
    /// already pre-bound by the `push_frame` that opened it. Given a scope of
    /// their own they would read as an inner block redeclaring every field, and
    /// `class C(val step: Int) { val doubled: Int = step * 2 }` alpha-renamed
    /// `doubled` to a local that nothing ever read: `c.doubled` answered `null`.
    /// Declaring into the frame-root scope itself makes the statement and the
    /// pre-binding one binding again. A block NESTED in the body still pushes,
    /// so a genuine shadow inside it still renames.
    fn walk_block_in(&mut self, stmts: &mut Vec<Stmt>, scoped: bool) -> Result<(), String> {
        if scoped {
            self.push_scope();
        }
        let mut ids: HashMap<usize, usize> = HashMap::new();
        for (i, s) in stmts.iter().enumerate() {
            if let StmtKind::DefDecl(f) = &s.kind {
                let tag = self.tag();
                let li = self.lifted.len();
                self.lifted.push(Lifted {
                    tag: tag.clone(),
                    base: f.name.clone(),
                    params: f.params.clone(),
                    sig: f.sig.clone(),
                    ret_ty: f.ret_ty.clone(),
                    type_params: f.type_params.clone(),
                    body: Vec::new(),
                    captures: Vec::new(),
                    scope_base: 0,
                    assigns: HashSet::new(),
                    refs: HashSet::new(),
                });
                self.lifted_idx.insert(tag.clone(), li);
                if let Some(sc) = self.scopes.last_mut() {
                    // Two `def`s of one name in the SAME block are a Scala
                    // OVERLOAD, not a shadow — the inner-shadows-outer rule
                    // applies across nested blocks, and there is no nesting
                    // here. Overwriting the binding pointed every call at
                    // whichever was written last, including the calls that
                    // syntactically preceded the second definition, so
                    // `def g(x: Int) = "int"; def g(x: String) = "str"`
                    // answered `str` for BOTH calls and `def h() = "h0";
                    // def h(x: Int) = "h1"` answered `h1` for both. Neither
                    // printed a diagnostic. A class/object member overload is
                    // already refused for the same reason (see
                    // `Compiler::overload_arities`); this is the flat namespace
                    // catching up.
                    if sc.names.contains_key(&f.name) {
                        return Err(format!(
                            "scalars: `{}` is declared twice in one block; overloading a \
                             block-level `def` is not supported (a class member's overload \
                             resolves by argument count, a local one does not)",
                            f.name
                        ));
                    }
                    sc.names.insert(f.name.clone(), Binding::Fun(tag));
                }
                ids.insert(i, li);
            }
        }
        for (i, s) in stmts.iter_mut().enumerate() {
            match &mut s.kind {
                StmtKind::DefDecl(f) => {
                    let li = ids[&i];
                    // A parameter default is spliced in at each call, which
                    // sits in this block, so its names resolve here — a
                    // default calling a sibling local `def` must reach that
                    // `def`'s lifted name and capture arguments too.
                    let mut sig = std::mem::take(&mut self.lifted[li].sig);
                    for p in &mut sig {
                        if let Some(d) = &mut p.default {
                            self.walk_expr(d)?;
                        }
                    }
                    self.lifted[li].sig = sig;
                    let mut body = std::mem::take(&mut f.body);
                    // The givens around the `def` stay in scope in its body, as
                    // captures where they are locals.
                    let givens = self.scopes.iter().flat_map(|s| &s.givens);
                    body.splice(
                        0..0,
                        givens
                            .filter(|(n, _)| !f.params.contains(n))
                            .map(|(n, ty)| crate::parser::given_mark(n.clone(), ty.clone(), true)),
                    );
                    let params = f.params.clone();
                    self.push_frame(params);
                    self.note_using(&f.params, &f.sig);
                    self.lifted[li].scope_base = self.scopes.len() - 1;
                    self.lift_stack.push(li);
                    let res = self.walk_block(&mut body);
                    self.lift_stack.pop();
                    self.pop_frame();
                    res?;
                    self.lifted[li].body = body;
                }
                _ => {
                    self.note_given(s);
                    self.walk_stmt(s)?
                }
            }
        }
        stmts.retain(|s| !matches!(s.kind, StmtKind::DefDecl(_)));
        if scoped {
            self.pop_scope();
        }
        Ok(())
    }

    fn walk_stmt(&mut self, s: &mut Stmt) -> Result<(), String> {
        match &mut s.kind {
            StmtKind::DefDecl(_) | StmtKind::TypeDecl(_) => {
                unreachable!("handled by walk_block and `scoping`")
            }
            StmtKind::Local {
                name, init, is_val, ..
            } => {
                if let Some(e) = init {
                    self.walk_expr(e)?;
                }
                // Bound only after its initializer, so `val x = x` reads the
                // outer `x` exactly as the compiler lowers it.
                let n = name.clone();
                let was_val = *is_val;
                *name = self.bind_value(&n);
                if was_val {
                    self.immutable.insert(name.clone());
                }
                Ok(())
            }
            // `val (a, b) = pair` — the initializer is walked first, then every
            // name the pattern binds enters the current scope.
            StmtKind::Destructure { pat, init } => {
                self.walk_expr(init)?;
                self.rebind_pattern(pat);
                Ok(())
            }
            StmtKind::Assign { name, op, value } => {
                self.walk_expr(value)?;
                let n = name.clone();
                if let Some(g) = self.lookup(&n) {
                    *name = g;
                }
                let n = name.clone();
                // `buf += x` on a `val` is NOT a rebinding. Scala rejects a
                // write to a `val`, so the only reading that compiles is the
                // growable MEMBER call (SLS 6.12.4), and the compiler emits
                // exactly that. Recording it as an assignment made a local `def`
                // that merely appended to a captured `ListBuffer` fail with
                // "a captured binding is read-only here", which is a refusal of
                // a program Scala runs.
                let member_call = *op != AssignOp::Assign && self.immutable.contains(&n);
                if let Some(&l) = self.lift_stack.last() {
                    if !member_call {
                        self.lifted[l].assigns.insert(n);
                    }
                }
                Ok(())
            }
            // The target is mutated through a handle, not rebound, so unlike
            // `Assign` it records no `assigns` entry for the lifted `def`.
            StmtKind::PlaceAssign { place, value, .. } => {
                self.walk_expr(place)?;
                self.walk_expr(value)
            }
            StmtKind::Expr(e) => self.walk_expr(e),
            StmtKind::If { cond, then, els } => {
                self.walk_expr(cond)?;
                self.walk_block(then)?;
                self.walk_block(els)
            }
            StmtKind::While { cond, body } => {
                self.walk_expr(cond)?;
                self.walk_block(body)
            }
            StmtKind::Return(e) => match e {
                Some(e) => self.walk_expr(e),
                None => Ok(()),
            },
        }
    }

    fn walk_expr(&mut self, e: &mut Expr) -> Result<(), String> {
        match e {
            Expr::NamedArg { value, .. } => self.walk_expr(value),
            Expr::Var(name) => {
                if let Some(g) = self.lookup(name) {
                    self.note_call(&g);
                    *name = g;
                }
                Ok(())
            }
            Expr::Call { name, args, .. } => {
                for a in args.iter_mut() {
                    self.walk_expr(a)?;
                }
                if let Some(g) = self.lookup(name) {
                    self.note_call(&g);
                    *name = g;
                }
                Ok(())
            }
            Expr::Method {
                recv, name, args, ..
            } => {
                self.walk_expr(recv)?;
                for a in args.iter_mut() {
                    self.walk_expr(a)?;
                }
                // `xs ++= ys` on a `var` may rebind it to `xs ++ ys` (see
                // `Compiler::var_bulk_assign`), so a lifted `def` doing it
                // writes the captured binding, exactly as `xs += y` does.
                if let (Expr::Var(n), "++=" | "--=") = (&**recv, name.as_str()) {
                    if !self.immutable.contains(n) {
                        if let Some(&l) = self.lift_stack.last() {
                            self.lifted[l].assigns.insert(n.clone());
                        }
                    }
                }
                Ok(())
            }
            // Both halves are ordinary expressions: the target is read (and
            // written) and the operand is evaluated, so a `def` named in either
            // needs the same resolution it would anywhere else.
            Expr::CompoundAssign { target, value, .. } => {
                self.walk_expr(target)?;
                self.walk_expr(value)?;
                Ok(())
            }
            Expr::New { args, .. } => {
                for a in args.iter_mut() {
                    self.walk_expr(a)?;
                }
                Ok(())
            }
            Expr::Copy { recv, updates, .. } => {
                self.walk_expr(recv)?;
                for (_, v) in updates.iter_mut() {
                    self.walk_expr(v)?;
                }
                Ok(())
            }
            Expr::Unary { rhs, .. } => self.walk_expr(rhs),
            Expr::Binary { lhs, rhs, .. } => {
                self.walk_expr(lhs)?;
                self.walk_expr(rhs)
            }
            Expr::Println { arg, .. } => match arg {
                Some(a) => self.walk_expr(a),
                None => Ok(()),
            },
            Expr::If { cond, then, els } => {
                self.walk_expr(cond)?;
                self.walk_expr(then)?;
                match els {
                    Some(x) => self.walk_expr(x),
                    None => Ok(()),
                }
            }
            Expr::Block(stmts) => self.walk_block(stmts),
            Expr::Match { scrut, arms } => {
                self.walk_expr(scrut)?;
                for arm in arms.iter_mut() {
                    self.push_scope();
                    self.rebind_pattern(&mut arm.pat);
                    if let Some(g) = &mut arm.guard {
                        self.walk_expr(g)?;
                    }
                    self.walk_block(&mut arm.body)?;
                    self.pop_scope();
                }
                Ok(())
            }
            Expr::Try {
                body,
                catches,
                finalizer,
            } => {
                self.walk_block(body)?;
                for arm in catches.iter_mut() {
                    self.push_scope();
                    self.rebind_pattern(&mut arm.pat);
                    if let Some(g) = &mut arm.guard {
                        self.walk_expr(g)?;
                    }
                    self.walk_block(&mut arm.body)?;
                    self.pop_scope();
                }
                if let Some(f) = finalizer {
                    self.walk_block(f)?;
                }
                Ok(())
            }
            Expr::Throw { value, .. } => self.walk_expr(value),
            Expr::Format { value, .. } => self.walk_expr(value),
            Expr::ForYield { enums, body } | Expr::ForEach { enums, body } => {
                self.push_scope();
                for en in enums.iter_mut() {
                    match en {
                        ForEnum::Gen {
                            name,
                            start,
                            end,
                            step,
                            ..
                        } => {
                            self.walk_expr(start)?;
                            self.walk_expr(end)?;
                            if let Some(s) = step {
                                self.walk_expr(s)?;
                            }
                            let n = name.clone();
                            *name = self.bind_value(&n);
                        }
                        ForEnum::GenColl { pat, coll, .. } => {
                            self.walk_expr(coll)?;
                            self.rebind_pattern(pat);
                        }
                        ForEnum::Guard(g) => self.walk_expr(g)?,
                        ForEnum::Val { name, value } => {
                            self.walk_expr(value)?;
                            let n = name.clone();
                            *name = self.bind_value(&n);
                        }
                        ForEnum::ValPat { pat, value } => {
                            self.walk_expr(value)?;
                            self.rebind_pattern(pat);
                        }
                    }
                }
                self.walk_expr(body)?;
                self.pop_scope();
                Ok(())
            }
            Expr::Lambda { params, body, .. } => {
                // A lambda body is its own frame: the compiler captures its free
                // enclosing locals as upvalues, so a `def` nested inside it that
                // reads one gets the value threaded through the lambda.
                self.push_frame(params.clone());
                self.walk_expr(body)?;
                self.pop_frame();
                Ok(())
            }
            Expr::Tuple(elems) | Expr::Collection { elems, .. } => {
                for el in elems.iter_mut() {
                    self.walk_expr(el)?;
                }
                // A cell handed to a class (see `crate::scoping`) can only come
                // from a `def` that was handed the cell itself.
                if let Expr::Collection { ctor, elems, .. } = e {
                    if let (true, [Expr::Var(n)], Some(&l)) = (
                        ctor == REF_CAPTURE,
                        elems.as_slice(),
                        self.lift_stack.last(),
                    ) {
                        self.lifted[l].assigns.insert(n.clone());
                    }
                }
                Ok(())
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
            | Expr::Placeholder => Ok(()),
        }
    }

    // ── capture propagation ─────────────────────────────────────────────────

    /// Propagate capture sets across calls until stable: a local `def` that
    /// calls another must supply that callee's captures, and any it cannot see
    /// in its own frame it has to capture itself.
    fn fixpoint(&mut self) -> Result<(), String> {
        loop {
            let mut changed = false;
            for i in 0..self.edges.len() {
                let (caller, callee) = (self.edges[i].caller, self.edges[i].callee);
                let needed = self.lifted[callee].captures.clone();
                for c in needed {
                    if self.edges[i].visible.contains(&c) {
                        continue; // the caller's own frame supplies it
                    }
                    let Some(l) = caller else { continue };
                    if l == callee {
                        continue; // direct recursion: already a parameter
                    }
                    if self.lifted[l].params.contains(&c) || self.lifted[l].captures.contains(&c) {
                        continue;
                    }
                    self.lifted[l].captures.push(c);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        // A capture the body ASSIGNS travels by reference: a by-value copy
        // would take the write with it when the call returns. So does one it
        // passes on to a `def` that needs it by reference, since only the cell
        // it was handed can be handed on.
        for l in &mut self.lifted {
            l.refs = l
                .captures
                .iter()
                .filter(|c| l.assigns.contains(*c))
                .cloned()
                .collect();
        }
        loop {
            let mut changed = false;
            for i in 0..self.edges.len() {
                let (Some(caller), callee) = (self.edges[i].caller, self.edges[i].callee) else {
                    continue;
                };
                let needed: Vec<String> = self.lifted[callee].refs.iter().cloned().collect();
                for c in needed {
                    if self.lifted[caller].captures.contains(&c)
                        && self.lifted[caller].refs.insert(c)
                    {
                        changed = true;
                    }
                }
            }
            if !changed {
                break;
            }
        }
        Ok(())
    }
}

// ── call-site rewrite ───────────────────────────────────────────────────────

/// Append each lifted `def`'s captures to every call of it, and turn a bare
/// reference into the equivalent call / eta-expansion.
fn pass_calls(prog: &mut Program, sigs: &HashMap<String, Sig>) {
    cs_block(&mut prog.main, sigs);
    for f in &mut prog.functions {
        cs_block(&mut f.body, sigs);
        for p in &mut f.sig {
            if let Some(d) = &mut p.default {
                cs_expr(d, sigs);
            }
        }
    }
    for c in &mut prog.classes {
        cs_block(&mut c.body, sigs);
        for m in &mut c.methods {
            cs_block(&mut m.body, sigs);
        }
    }
    for o in &mut prog.objects {
        cs_block(&mut o.body, sigs);
        for m in &mut o.methods {
            cs_block(&mut m.body, sigs);
        }
    }
}

fn cs_block(stmts: &mut [Stmt], sigs: &HashMap<String, Sig>) {
    for s in stmts {
        match &mut s.kind {
            StmtKind::Local { init, .. } => {
                if let Some(e) = init {
                    cs_expr(e, sigs);
                }
            }
            StmtKind::Destructure { init, .. } => cs_expr(init, sigs),
            StmtKind::Assign { value, .. } => cs_expr(value, sigs),
            StmtKind::PlaceAssign { place, value, .. } => {
                cs_expr(place, sigs);
                cs_expr(value, sigs);
            }
            StmtKind::Expr(e) => cs_expr(e, sigs),
            StmtKind::If { cond, then, els } => {
                cs_expr(cond, sigs);
                cs_block(then, sigs);
                cs_block(els, sigs);
            }
            StmtKind::While { cond, body } => {
                cs_expr(cond, sigs);
                cs_block(body, sigs);
            }
            StmtKind::Return(e) => {
                if let Some(e) = e {
                    cs_expr(e, sigs);
                }
            }
            StmtKind::DefDecl(_) | StmtKind::TypeDecl(_) => {
                unreachable!("removed by `resolve` and `scoping`")
            }
        }
    }
}

fn cs_expr(e: &mut Expr, sigs: &HashMap<String, Sig>) {
    match e {
        Expr::NamedArg { value, .. } => cs_expr(value, sigs),
        Expr::Call { name, args, .. } => {
            for a in args.iter_mut() {
                cs_expr(a, sigs);
            }
            if let Some(sig) = sigs.get(name) {
                *name = sig.name.clone();
                args.extend(sig.captures.iter().map(|c| sig.capture_arg(c)));
            }
        }
        Expr::Var(name) => {
            if let Some(sig) = sigs.get(name) {
                if sig.captures.is_empty() {
                    // No threading needed: the compiler's own paren-less-call and
                    // eta-expansion handling of a bare `def` name still applies.
                    *name = sig.name.clone();
                    return;
                }
                let call = Expr::Call {
                    name: sig.name.clone(),
                    args: sig
                        .params
                        .iter()
                        .map(|p| Expr::Var(p.clone()))
                        .chain(sig.captures.iter().map(|c| sig.capture_arg(c)))
                        .collect(),
                    line: 0,
                };
                // Parameterless: a bare reference *is* the call. Otherwise it is
                // a function value, so eta-expand over the declared parameters.
                *e = if sig.params.is_empty() {
                    call
                } else {
                    Expr::Lambda {
                        params: sig.params.clone(),
                        body: Box::new(call),
                        partial: false,
                    }
                };
            }
        }
        Expr::Method { recv, args, .. } => {
            cs_expr(recv, sigs);
            for a in args.iter_mut() {
                cs_expr(a, sigs);
            }
        }
        Expr::CompoundAssign { target, value, .. } => {
            cs_expr(target, sigs);
            cs_expr(value, sigs);
        }
        Expr::New { args, .. } => {
            for a in args.iter_mut() {
                cs_expr(a, sigs);
            }
        }
        Expr::Copy { recv, updates, .. } => {
            cs_expr(recv, sigs);
            for (_, v) in updates.iter_mut() {
                cs_expr(v, sigs);
            }
        }
        Expr::Unary { rhs, .. } => cs_expr(rhs, sigs),
        Expr::Binary { lhs, rhs, .. } => {
            cs_expr(lhs, sigs);
            cs_expr(rhs, sigs);
        }
        Expr::Println { arg, .. } => {
            if let Some(a) = arg {
                cs_expr(a, sigs);
            }
        }
        Expr::If { cond, then, els } => {
            cs_expr(cond, sigs);
            cs_expr(then, sigs);
            if let Some(x) = els {
                cs_expr(x, sigs);
            }
        }
        Expr::Block(stmts) => cs_block(stmts, sigs),
        Expr::Match { scrut, arms } => {
            cs_expr(scrut, sigs);
            for arm in arms {
                if let Some(g) = &mut arm.guard {
                    cs_expr(g, sigs);
                }
                cs_block(&mut arm.body, sigs);
            }
        }
        Expr::Try {
            body,
            catches,
            finalizer,
        } => {
            cs_block(body, sigs);
            for arm in catches {
                if let Some(g) = &mut arm.guard {
                    cs_expr(g, sigs);
                }
                cs_block(&mut arm.body, sigs);
            }
            if let Some(f) = finalizer {
                cs_block(f, sigs);
            }
        }
        Expr::Throw { value, .. } => cs_expr(value, sigs),
        Expr::Format { value, .. } => cs_expr(value, sigs),
        Expr::ForYield { enums, body } | Expr::ForEach { enums, body } => {
            for en in enums.iter_mut() {
                match en {
                    ForEnum::Gen {
                        start, end, step, ..
                    } => {
                        cs_expr(start, sigs);
                        cs_expr(end, sigs);
                        if let Some(s) = step {
                            cs_expr(s, sigs);
                        }
                    }
                    ForEnum::GenColl { coll, .. } => cs_expr(coll, sigs),
                    ForEnum::Guard(g) => cs_expr(g, sigs),
                    ForEnum::Val { value, .. } => cs_expr(value, sigs),
                    ForEnum::ValPat { value, .. } => cs_expr(value, sigs),
                }
            }
            cs_expr(body, sigs);
        }
        Expr::Lambda { body, .. } => cs_expr(body, sigs),
        Expr::Tuple(elems) | Expr::Collection { elems, .. } => {
            for el in elems.iter_mut() {
                cs_expr(el, sigs);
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
