//! Lexical scoping of nested TYPES: what a `class`, `trait` or `object`
//! declared inside another definition may name from around it.
//!
//! The parser files every type in one flat list, wherever it was written, and
//! the compiler emits a class's members as subroutines that see `this` and the
//! program's globals. Scala gives a nested type more than that, and this pass
//! supplies the difference as closure conversion does:
//!
//! * a local class (or a `new T { … }`) reading a local of the enclosing `def`
//!   gets that local as a CAPTURE — a hidden constructor argument kept in a
//!   field (see [`Capture`]), as `scalac`'s `n$1`. A `var` travels as its heap
//!   cell, so writes on either side are shared, and a local `def`, a `lazy val`
//!   or a by-name parameter as a function value;
//! * a class nested in a class reads the enclosing instance's members through
//!   a captured `Outer$this`, `scalac`'s `$outer`. The instance is `this` at a
//!   `new Inner` written inside `Outer`, and `o` at a `new o.Inner`;
//! * a type nested in a singleton `object` reaches that object's members by
//!   its name, which needs no capture at all;
//! * a local `object` holding state or reading its surroundings is one instance
//!   per evaluation of its block, so it becomes a class and a `lazy val`.
//!
//! Which names a class captures depends on the classes it constructs, extends
//! and contains, so the program is walked until the capture sets are stable and
//! the last walk's rewrite is the answer. Runs before [`crate::resolve`], on
//! SOURCE names: a capture is an ordinary read at the `new`, which that pass
//! then renames and threads through lifted `def`s like any other.

use crate::ast::*;
use std::collections::{HashMap, HashSet};

/// The reserved collection constructor wrapping the captures a `new` supplies,
/// always its last argument.
pub const CAPTURES: &str = "$caps";

/// The named argument carrying the instance a `new o.Inner(…)` is written on.
pub const OUTER_ARG: &str = "$outer";

/// Close every nested type of `prog` over its surroundings.
pub fn close_types(prog: &mut Program) -> Result<(), String> {
    if prog.classes.is_empty() && prog.objects.is_empty() {
        return Ok(());
    }
    let mut caps: HashMap<String, Vec<Cap>> = HashMap::new();
    let mut to_class: HashSet<String> = HashSet::new();
    loop {
        let mut out = prog.clone();
        let mut pass = Pass::new(&mut out, caps.clone(), to_class.clone());
        pass.program(&mut out)?;
        let stable = pass.to_class == to_class
            && pass.caps.iter().all(|(class, now)| {
                now.len() == caps.get(class).map_or(0, Vec::len) || now.is_empty()
            });
        if stable {
            pass.finish(&mut out);
            *prog = out;
            return Ok(());
        }
        // A converted object shifts the identities captures are keyed by.
        caps = if pass.to_class == to_class {
            std::mem::take(&mut pass.caps)
        } else {
            HashMap::new()
        };
        to_class = std::mem::take(&mut pass.to_class);
    }
}

/// What a capture refers to.
#[derive(Clone, PartialEq)]
enum Key {
    /// A local binding, by its identity in the walk (which visits declarations
    /// in the same order every time).
    Bind(u32),
    /// The enclosing instance of the named class.
    This(String),
}

/// How a captured local travels.
#[derive(Clone, PartialEq)]
enum Kind {
    /// An immutable value.
    Value,
    /// A `var`: its heap cell.
    Cell,
    /// A `lazy val`, a by-name parameter or a parameterless local `def`: a
    /// function run at each read.
    Thunk,
    /// A local `def` with parameters: a function value, with the signature its
    /// calls are completed from.
    Fun(Vec<String>, Vec<ParamSig>),
}

#[derive(Clone, PartialEq)]
struct Cap {
    key: Key,
    /// The source name (empty for an enclosing instance).
    source: String,
    /// The hidden field's name.
    field: String,
    kind: Kind,
    ty: Option<String>,
    /// See [`Bind::given`].
    given: bool,
}

#[derive(Clone)]
struct Bind {
    id: u32,
    kind: Kind,
    ty: Option<String>,
    /// A `using` parameter or a block's given, which a body may read without
    /// naming it.
    given: bool,
}

enum Layer {
    /// A block, a parameter list or a pattern's binders. `global` marks one
    /// whose bindings compile to program globals (a block of the entry body).
    Block {
        binds: HashMap<String, Bind>,
        global: bool,
    },
    /// The body of a class or object.
    Type(TypeLayer),
}

struct TypeLayer {
    name: String,
    is_class: bool,
    /// The code inside does not compile as a member of the type (an extension
    /// method hoisted out of an `object`), so even its own members need the
    /// object's name.
    foreign: bool,
}

/// What a name read inside a type resolves to.
enum Hit {
    /// Nothing to rewrite.
    Leave,
    Captured(Cap),
    /// A member of the enclosing instance or object the expression denotes.
    Member(Expr),
}

/// The shape of a declared type, which outlives its declaration being taken
/// apart by the walk.
struct Shape {
    members: HashSet<String>,
    /// The supertypes, and those a self type adds.
    parents: Vec<String>,
    is_case: bool,
}

struct Pass {
    layers: Vec<Layer>,
    /// Whether the walk is in the entry body's own frame.
    entry_frame: bool,
    next_id: u32,
    caps: HashMap<String, Vec<Cap>>,
    to_class: HashSet<String>,
    class_shapes: HashMap<String, Shape>,
    object_shapes: HashMap<String, Shape>,
    /// Declarations not walked yet, and the walked ones.
    classes: HashMap<String, ClassDecl>,
    objects: HashMap<String, ObjectDecl>,
    done_classes: HashMap<String, ClassDecl>,
    done_objects: HashMap<String, ObjectDecl>,
    class_order: Vec<String>,
    object_order: Vec<String>,
    funcs: HashMap<String, Func>,
    member_types: HashMap<String, Vec<String>>,
    self_aliases: HashMap<String, String>,
    /// Objects that must stay singletons: an implicit instance is reached by
    /// name from anywhere in the program.
    pinned: HashSet<String>,
}

fn stmt(kind: StmtKind) -> Stmt {
    Stmt { line: 0, kind }
}

fn call_method(recv: Expr, name: &str, args: Vec<Expr>) -> Expr {
    Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args,
        line: 0,
    }
}

/// The class a local `object` is turned into.
fn object_class(name: &str) -> String {
    format!("{name}$obj")
}

/// The declared type of a binding, or the one its initializer spells.
fn binding_type(ty: &Option<String>, init: Option<&Expr>) -> Option<String> {
    ty.clone().or_else(|| {
        Some(
            match init? {
                Expr::Int(_) => "Int",
                Expr::Long(_) => "Long",
                Expr::Float(_) => "Double",
                Expr::Bool(_) => "Boolean",
                Expr::Char(_) => "Char",
                Expr::Str(_) => "String",
                Expr::New { name, .. } => name,
                _ => return None,
            }
            .to_string(),
        )
    })
}

fn pattern_names(p: &Pattern, out: &mut Vec<String>) {
    match p {
        Pattern::Bind(n) | Pattern::Rest(Some(n)) => out.push(n.clone()),
        Pattern::Typed { name, .. } if name != "_" => out.push(name.clone()),
        Pattern::Constructor { elems, .. } | Pattern::Tuple(elems) | Pattern::Alt(elems) => {
            elems.iter().for_each(|e| pattern_names(e, out))
        }
        Pattern::At { name, pat } => {
            out.push(name.clone());
            pattern_names(pat, out);
        }
        Pattern::Cons(h, t) => {
            pattern_names(h, out);
            pattern_names(t, out);
        }
        _ => {}
    }
}

fn class_shape(c: &ClassDecl) -> Shape {
    Shape {
        members: c
            .field_names
            .iter()
            .cloned()
            .chain(c.methods.iter().map(|m| m.name.clone()))
            .collect(),
        parents: c.parents.clone(),
        is_case: c.is_case,
    }
}

fn local_names(body: &[Stmt]) -> impl Iterator<Item = String> + '_ {
    body.iter().filter_map(|s| match &s.kind {
        StmtKind::Local { name, .. } => Some(name.clone()),
        _ => None,
    })
}

impl Pass {
    fn new(prog: &mut Program, caps: HashMap<String, Vec<Cap>>, to_class: HashSet<String>) -> Self {
        let mut pass = Pass {
            layers: Vec::new(),
            entry_frame: false,
            next_id: 0,
            caps,
            to_class,
            class_shapes: HashMap::new(),
            object_shapes: HashMap::new(),
            classes: HashMap::new(),
            objects: HashMap::new(),
            done_classes: HashMap::new(),
            done_objects: HashMap::new(),
            class_order: Vec::new(),
            object_order: Vec::new(),
            funcs: HashMap::new(),
            member_types: prog.member_types.clone(),
            self_aliases: prog.self_aliases.clone(),
            pinned: prog
                .implicits
                .iter()
                .map(|(n, _)| n.split('.').next().unwrap_or(n).to_string())
                .collect(),
        };
        for c in std::mem::take(&mut prog.classes) {
            pass.class_shapes.insert(c.name.clone(), class_shape(&c));
            pass.class_order.push(c.name.clone());
            pass.classes.insert(c.name.clone(), c);
        }
        for o in std::mem::take(&mut prog.objects) {
            pass.object_order.push(o.name.clone());
            let shape = Shape {
                members: local_names(&o.body)
                    .chain(o.methods.iter().map(|m| m.name.clone()))
                    .collect(),
                parents: o.parents.clone(),
                is_case: o.is_case,
            };
            pass.object_shapes.insert(o.name.clone(), shape);
            pass.objects.insert(o.name.clone(), o);
        }
        for (owner, types) in &prog.self_types {
            if let Some(s) = pass.class_shapes.get_mut(owner) {
                s.parents.extend(types.iter().cloned());
            }
        }
        let mut converted: Vec<String> = pass.to_class.iter().cloned().collect();
        converted.sort();
        for name in converted {
            pass.object_to_class(&name);
        }
        pass
    }

    /// Replace the declaration of the local `object name` by the class its
    /// block instantiates.
    fn object_to_class(&mut self, name: &str) {
        let Some(o) = self.objects.remove(name) else {
            return;
        };
        self.object_shapes.remove(name);
        self.object_order.retain(|n| n != name);
        let class = object_class(name);
        let decl = ClassDecl {
            name: class.clone(),
            is_case: false,
            is_trait: false,
            parents: o.parents,
            super_args: o.super_args,
            params: Vec::new(),
            param_defaults: Vec::new(),
            first_list: None,
            param_by_name: Vec::new(),
            param_tys: Vec::new(),
            field_names: local_names(&o.body).collect(),
            body: o.body,
            methods: o.methods,
            captures: Vec::new(),
        };
        self.class_shapes.insert(class.clone(), class_shape(&decl));
        self.class_order.push(class.clone());
        if let Some(nested) = self.member_types.remove(name) {
            self.member_types.insert(class.clone(), nested);
        }
        self.classes.insert(class, decl);
    }

    // ── declarations ────────────────────────────────────────────────────────

    fn program(&mut self, prog: &mut Program) -> Result<(), String> {
        self.entry_frame = true;
        self.statements(&mut prog.main)?;
        self.entry_frame = false;
        for f in std::mem::take(&mut prog.functions) {
            self.funcs.insert(f.name.clone(), f);
        }
        // A type written at the top level sees nothing but globals; a nested
        // one is walked where it was written.
        let nested: HashSet<String> = prog
            .local_types
            .iter()
            .chain(prog.member_types.values().flatten())
            .cloned()
            .chain(self.to_class.iter().map(|o| object_class(o)))
            .collect();
        for name in self.class_order.clone() {
            if !nested.contains(&name) && !name.starts_with("$anon") {
                self.declared(&name)?;
            }
        }
        for name in self.object_order.clone() {
            if !nested.contains(&name) {
                self.declared(&name)?;
            }
        }
        let mut names: Vec<String> = self.funcs.keys().cloned().collect();
        names.sort();
        for name in names {
            // An auxiliary constructor was walked with its class.
            let Some(mut f) = self.funcs.remove(&name) else {
                continue;
            };
            let depth = self.layers.len();
            let owners = prog.func_owners.get(&name).cloned().unwrap_or_default();
            // Only an object's `def`s are hoisted, so a name its companion class
            // shares is the object's.
            let in_objects = |o: &String| {
                self.object_shapes.contains_key(o) || !self.class_shapes.contains_key(o)
            };
            if owners.iter().all(in_objects) {
                for o in owners {
                    if self.object_shapes.contains_key(&o) {
                        self.layers.push(Layer::Type(TypeLayer {
                            name: o,
                            is_class: false,
                            foreign: true,
                        }));
                    }
                }
            }
            self.func(&mut f)?;
            self.layers.truncate(depth);
            prog.functions.push(f);
        }
        // Whatever no walk reached (a class written in a constructor default)
        // still has to be compiled.
        for name in self.class_order.clone() {
            self.declared(&name)?;
        }
        for name in self.object_order.clone() {
            self.declared(&name)?;
        }
        Ok(())
    }

    /// File the walked declarations back, each class with its captures.
    fn finish(mut self, prog: &mut Program) {
        for name in &self.class_order {
            let Some(mut c) = self.done_classes.remove(name) else {
                continue;
            };
            for cap in self.caps.get(name).into_iter().flatten() {
                c.field_names.push(cap.field.clone());
                c.captures.push(Capture {
                    name: cap.field.clone(),
                    ty: cap.ty.clone(),
                    by_ref: cap.kind == Kind::Cell,
                    given: cap.given.then(|| match cap.kind {
                        Kind::Thunk => format!("{}.apply", cap.field),
                        _ => cap.field.clone(),
                    }),
                });
            }
            prog.classes.push(c);
        }
        for name in &self.object_order {
            prog.objects.extend(self.done_objects.remove(name));
        }
        for f in &mut prog.functions {
            let Some(class) = aux_ctor_class(&f.name) else {
                continue;
            };
            for cap in self.caps.get(class).into_iter().flatten() {
                f.params.push(cap.field.clone());
                f.sig.push(ParamSig {
                    ty: cap.ty.clone(),
                    by_ref: cap.kind == Kind::Cell,
                    ..ParamSig::default()
                });
                f.captured += 1;
            }
        }
        prog.functions.extend(self.funcs.into_values());
    }

    /// Walk the class and/or object declared as `name`, in the current scope.
    fn declared(&mut self, name: &str) -> Result<(), String> {
        let entry = std::mem::replace(&mut self.entry_frame, false);
        if let Some(mut c) = self.classes.remove(name) {
            self.layers.push(Layer::Type(TypeLayer {
                name: name.to_string(),
                is_class: true,
                foreign: false,
            }));
            self.class(&mut c)?;
            self.layers.pop();
            self.done_classes.insert(name.to_string(), c);
        }
        if let Some(mut o) = self.objects.remove(name) {
            self.layers.push(Layer::Type(TypeLayer {
                name: name.to_string(),
                is_class: false,
                foreign: false,
            }));
            for p in o.parents.clone() {
                if self.caps.get(&p).is_some_and(|c| !c.is_empty()) {
                    self.want_class(name);
                }
            }
            for nested in self.member_types.get(name).cloned().unwrap_or_default() {
                if self.to_class.contains(&nested) {
                    self.want_class(name);
                }
                self.declared(&nested)?;
            }
            for a in &mut o.super_args {
                self.expr(a)?;
            }
            self.statements(&mut o.body)?;
            for m in &mut o.methods {
                self.func(m)?;
            }
            self.layers.pop();
            self.done_objects.insert(name.to_string(), o);
        }
        self.entry_frame = entry;
        Ok(())
    }

    /// Walk `c` with its layer already open.
    fn class(&mut self, c: &mut ClassDecl) -> Result<(), String> {
        // An instance is one of its supertypes too, whose members read their
        // own captures out of it.
        for p in &c.parents {
            for cap in self.caps.get(p).cloned().unwrap_or_default() {
                self.supply(&cap, None, true)?;
            }
        }
        // The `using` parameters of the `def` around a local class are givens in
        // its body, which need not name them.
        let mut givens: Vec<(u32, String)> = self
            .layers
            .iter()
            .filter_map(|l| match l {
                Layer::Block { binds, .. } => Some(binds),
                Layer::Type(_) => None,
            })
            .flat_map(|binds| binds.iter().filter(|(_, b)| b.given))
            .map(|(name, b)| (b.id, name.clone()))
            .collect();
        givens.sort();
        for (_, name) in givens {
            self.lookup(&name);
        }
        for nested in self.member_types.get(&c.name).cloned().unwrap_or_default() {
            if self.to_class.contains(&nested) {
                self.member_object(c, &nested);
                self.declared(&object_class(&nested))?;
            } else {
                self.declared(&nested)?;
            }
        }
        for a in &mut c.super_args {
            self.expr(a)?;
        }
        self.statements(&mut c.body)?;
        for m in &mut c.methods {
            self.func(m)?;
        }
        let mut aux: Vec<String> = self
            .funcs
            .keys()
            .filter(|n| aux_ctor_class(n) == Some(&c.name))
            .cloned()
            .collect();
        aux.sort();
        for name in aux {
            if let Some(mut f) = self.funcs.remove(&name) {
                self.func(&mut f)?;
                self.funcs.insert(name, f);
            }
        }
        Ok(())
    }

    /// An `object` member of a class: one instance per enclosing instance,
    /// built at its first read.
    fn member_object(&mut self, c: &mut ClassDecl, name: &str) {
        let slot = format!("{name}$inst");
        c.field_names.push(slot.clone());
        c.body.insert(
            0,
            stmt(StmtKind::Local {
                is_val: false,
                is_lazy: false,
                ty: None,
                name: slot.clone(),
                init: Some(Expr::Null),
            }),
        );
        let build = stmt(StmtKind::Assign {
            name: slot.clone(),
            op: AssignOp::Assign,
            value: Expr::New {
                name: object_class(name),
                args: Vec::new(),
                line: 0,
            },
        });
        c.methods.push(Func {
            name: name.to_string(),
            params: Vec::new(),
            sig: Vec::new(),
            type_params: Vec::new(),
            ret_ty: Some(object_class(name)),
            captured: 0,
            body: vec![
                stmt(StmtKind::If {
                    cond: Expr::Binary {
                        op: BinOp::Eq,
                        lhs: Box::new(Expr::Var(slot.clone())),
                        rhs: Box::new(Expr::Null),
                    },
                    then: vec![build],
                    els: Vec::new(),
                }),
                stmt(StmtKind::Expr(Expr::Var(slot))),
            ],
            is_abstract: false,
        });
        if let Some(s) = self.class_shapes.get_mut(&c.name) {
            s.members.insert(name.to_string());
        }
    }

    fn func(&mut self, f: &mut Func) -> Result<(), String> {
        for p in &mut f.sig {
            if let Some(d) = &mut p.default {
                self.expr(d)?;
            }
        }
        let binds = f
            .params
            .iter()
            .enumerate()
            .map(|(i, p)| {
                let sig = f.sig.get(i);
                let kind = if sig.is_some_and(|s| s.by_name) {
                    Kind::Thunk
                } else {
                    Kind::Value
                };
                // A repeated parameter is a sequence inside the body.
                let ty = sig.filter(|s| !s.vararg).and_then(|s| s.ty.clone());
                (p.clone(), kind, ty)
            })
            .collect();
        let entry = std::mem::replace(&mut self.entry_frame, false);
        self.push_binds(binds);
        if let Some(Layer::Block { binds, .. }) = self.layers.last_mut() {
            for (p, _) in f
                .params
                .iter()
                .zip(&f.sig)
                .filter(|(_, s)| s.implicit_clause)
            {
                if let Some(b) = binds.get_mut(p) {
                    b.given = true;
                }
            }
        }
        self.block(&mut f.body)?;
        self.layers.pop();
        self.entry_frame = entry;
        Ok(())
    }

    // ── scopes ──────────────────────────────────────────────────────────────

    fn push_binds(&mut self, names: Vec<(String, Kind, Option<String>)>) {
        let mut binds = HashMap::new();
        for (name, kind, ty) in names {
            self.next_id += 1;
            let id = self.next_id;
            let given = false;
            binds.insert(
                name,
                Bind {
                    id,
                    kind,
                    ty,
                    given,
                },
            );
        }
        self.layers.push(Layer::Block {
            binds,
            global: self.entry_frame,
        });
    }

    fn push_pattern(&mut self, p: &Pattern) {
        let mut names = Vec::new();
        pattern_names(p, &mut names);
        self.push_binds(names.into_iter().map(|n| (n, Kind::Value, None)).collect());
    }

    fn members_contain(&self, layer: &TypeLayer, name: &str) -> bool {
        let shapes = if layer.is_class {
            &self.class_shapes
        } else {
            &self.object_shapes
        };
        let Some(shape) = shapes.get(&layer.name) else {
            return false;
        };
        let mut seen = HashSet::new();
        let mut todo = vec![shape];
        while let Some(s) = todo.pop() {
            if s.members.contains(name) {
                return true;
            }
            for p in &s.parents {
                if seen.insert(p) {
                    todo.extend(self.class_shapes.get(p));
                }
            }
        }
        false
    }

    /// Whether `class` is `of` or extends it.
    fn is_a(&self, class: &str, of: &str) -> bool {
        let mut seen = HashSet::new();
        let mut todo = vec![class.to_string()];
        while let Some(c) = todo.pop() {
            if c == of {
                return true;
            }
            if let Some(s) = self.class_shapes.get(&c) {
                todo.extend(
                    s.parents
                        .iter()
                        .filter(|p| seen.insert((*p).clone()))
                        .cloned(),
                );
            }
        }
        false
    }

    /// Ask for the local `object` to become a class on the next walk. A
    /// companion, a `case object` and an implicit instance are reached by name
    /// from places a local value is not, so those stay singletons.
    fn want_class(&mut self, object: &str) {
        let eligible = self
            .object_shapes
            .get(object)
            .is_some_and(|o| !o.is_case && !self.class_shapes.contains_key(object))
            && !self.pinned.contains(object);
        if eligible {
            self.to_class.insert(object.to_string());
        }
    }

    /// Add `cap` to every type in `crossed`; `false` when one of them is an
    /// `object`, which has no constructor to receive it.
    fn capture(&mut self, crossed: &[(String, bool)], cap: &Cap) -> bool {
        if let Some((object, _)) = crossed.iter().find(|(_, is_class)| !is_class) {
            let object = object.clone();
            self.want_class(&object);
            return false;
        }
        for (class, _) in crossed {
            let held = self.caps.entry(class.clone()).or_default();
            if !held.iter().any(|c| c.key == cap.key) {
                held.push(cap.clone());
            }
        }
        true
    }

    fn this_cap(class: &str) -> Cap {
        Cap {
            key: Key::This(class.to_string()),
            source: String::new(),
            field: format!("{class}$this"),
            kind: Kind::Value,
            ty: Some(class.to_string()),
            given: false,
        }
    }

    /// The expression for the enclosing instance of `class` (or of the object
    /// `class`), or `None` when the walk is not inside one.
    /// `exact` asks for the type written there, not a subclass standing between.
    fn enclosing(&mut self, class: &str, exact: bool) -> Option<Expr> {
        let mut crossed: Vec<(String, bool)> = Vec::new();
        for i in (0..self.layers.len()).rev() {
            let Layer::Type(t) = &self.layers[i] else {
                continue;
            };
            let (name, is_class) = (t.name.clone(), t.is_class);
            if is_class && (name == class || !exact && self.is_a(&name, class)) {
                if crossed.is_empty() {
                    return Some(Expr::Var("this".to_string()));
                }
                let cap = Self::this_cap(&name);
                return self.capture(&crossed, &cap).then_some(Expr::Var(cap.field));
            }
            if !is_class && name == class {
                return Some(Expr::Var(name));
            }
            crossed.push((name, is_class));
        }
        None
    }

    fn lookup(&mut self, name: &str) -> Hit {
        let mut crossed: Vec<(String, bool)> = Vec::new();
        for i in (0..self.layers.len()).rev() {
            match &self.layers[i] {
                Layer::Block { binds, global } => {
                    let Some(b) = binds.get(name) else { continue };
                    if crossed.is_empty() {
                        return Hit::Leave;
                    }
                    // A global `var` is shared as it is.
                    if *global && b.kind == Kind::Cell {
                        return Hit::Leave;
                    }
                    let cap = Cap {
                        key: Key::Bind(b.id),
                        source: name.to_string(),
                        field: format!("{name}$c{}", b.id),
                        kind: b.kind.clone(),
                        ty: b.ty.clone(),
                        given: b.given,
                    };
                    return if self.capture(&crossed, &cap) {
                        Hit::Captured(cap)
                    } else {
                        Hit::Leave
                    };
                }
                Layer::Type(t) => {
                    let alias = self.self_aliases.get(&t.name).is_some_and(|a| a == name);
                    if !alias && !self.members_contain(t, name) {
                        crossed.push((t.name.clone(), t.is_class));
                        continue;
                    }
                    if crossed.is_empty() && !t.foreign && !alias {
                        return Hit::Leave;
                    }
                    let class = t.name.clone();
                    let Some(recv) = self.enclosing(&class, true) else {
                        return Hit::Leave;
                    };
                    // `self =>` names the instance itself.
                    return Hit::Member(if alias {
                        recv
                    } else {
                        call_method(recv, name, Vec::new())
                    });
                }
            }
        }
        Hit::Leave
    }

    /// The argument supplying capture `cap` where the walk stands. With
    /// `inherit`, the innermost type is taking over a supertype's capture, so it
    /// is never its own answer.
    fn supply(&mut self, cap: &Cap, outer: Option<&Expr>, inherit: bool) -> Result<Expr, String> {
        let id = match &cap.key {
            Key::This(class) => {
                if let Some(o) = outer {
                    return Ok(o.clone());
                }
                let class = class.clone();
                let own = if inherit { self.layers.pop() } else { None };
                let found = self.enclosing(&class, false);
                let result = match (&own, found) {
                    (Some(Layer::Type(t)), Some(_)) => {
                        let crossed = [(t.name.clone(), t.is_class)];
                        self.capture(&crossed, cap);
                        Some(Expr::Var(cap.field.clone()))
                    }
                    (_, found) => found,
                };
                self.layers.extend(own);
                return result.ok_or_else(|| {
                    format!(
                        "scalars: an instance of {class} is needed to construct its inner class"
                    )
                });
            }
            Key::Bind(id) => *id,
        };
        let mut crossed: Vec<(String, bool)> = Vec::new();
        for i in (0..self.layers.len()).rev() {
            match &self.layers[i] {
                Layer::Type(t) => crossed.push((t.name.clone(), t.is_class)),
                Layer::Block { binds, .. } => {
                    let Some(b) = binds.get(&cap.source) else {
                        continue;
                    };
                    if b.id != id {
                        if crossed.is_empty() {
                            return Err(format!(
                                "scalars: `{}` is shadowed where a class capturing it is constructed",
                                cap.source
                            ));
                        }
                        continue;
                    }
                    let direct = crossed.is_empty();
                    self.capture(&crossed, cap);
                    let name = if direct { &cap.source } else { &cap.field };
                    let var = Expr::Var(name.clone());
                    return Ok(match &cap.kind {
                        Kind::Cell => Expr::Collection {
                            targs: Vec::new(),
                            ctor: REF_CAPTURE.to_string(),
                            elems: vec![var],
                        },
                        Kind::Thunk if direct => Expr::Lambda {
                            params: Vec::new(),
                            body: Box::new(var),
                            partial: false,
                        },
                        Kind::Fun(params, sig) if direct => fun_value(&cap.source, params, sig),
                        _ => var,
                    });
                }
            }
        }
        Err(format!(
            "scalars: `{}`, captured by a local class, is not in scope where it is constructed",
            cap.source
        ))
    }

    // ── statements ──────────────────────────────────────────────────────────

    /// A block with a scope of its own.
    fn block(&mut self, stmts: &mut Vec<Stmt>) -> Result<(), String> {
        let mut binds = Vec::new();
        for s in stmts.iter() {
            match &s.kind {
                StmtKind::Local {
                    name,
                    is_val,
                    is_lazy,
                    ty,
                    init,
                } => {
                    let kind = match (is_lazy, is_val) {
                        (true, _) => Kind::Thunk,
                        (_, true) => Kind::Value,
                        _ => Kind::Cell,
                    };
                    binds.push((name.clone(), kind, binding_type(ty, init.as_ref())));
                }
                StmtKind::Destructure { pat, .. } => {
                    let mut names = Vec::new();
                    pattern_names(pat, &mut names);
                    binds.extend(names.into_iter().map(|n| (n, Kind::Value, None)));
                }
                StmtKind::DefDecl(f) => {
                    let kind = if f.params.is_empty() {
                        Kind::Thunk
                    } else {
                        Kind::Fun(f.params.clone(), f.sig.clone())
                    };
                    binds.push((f.name.clone(), kind, None));
                }
                StmtKind::TypeDecl(names) => {
                    for n in names {
                        let stateful = self.objects.get(n).is_some_and(|o| {
                            o.body
                                .iter()
                                .any(|s| matches!(&s.kind, StmtKind::Local { is_val: false, .. }))
                        });
                        if stateful && !self.entry_frame {
                            self.want_class(n);
                        }
                        if self.classes.contains_key(&object_class(n)) {
                            binds.push((n.clone(), Kind::Thunk, None));
                        }
                    }
                }
                _ => {}
            }
        }
        self.push_binds(binds);
        self.statements(stmts)?;
        self.layers.pop();
        Ok(())
    }

    /// Walk `stmts` in the innermost open scope, declaring the types they name
    /// where they are written.
    fn statements(&mut self, stmts: &mut Vec<Stmt>) -> Result<(), String> {
        let mut out = Vec::with_capacity(stmts.len());
        for mut s in std::mem::take(stmts) {
            if let StmtKind::TypeDecl(names) = &s.kind {
                for n in names {
                    let class = object_class(n);
                    if self.classes.contains_key(&class) {
                        self.declared(&class)?;
                        let mut init = Expr::New {
                            name: class.clone(),
                            args: Vec::new(),
                            line: s.line,
                        };
                        self.expr(&mut init)?;
                        out.push(Stmt {
                            line: s.line,
                            kind: StmtKind::Local {
                                is_val: true,
                                is_lazy: true,
                                ty: Some(class),
                                name: n.clone(),
                                init: Some(init),
                            },
                        });
                    } else {
                        self.declared(n)?;
                    }
                }
                continue;
            }
            self.note_given(&s);
            self.statement(&mut s)?;
            out.push(s);
        }
        *stmts = out;
        Ok(())
    }

    /// Flag the binding a [`crate::parser::GIVEN_MARK`] statement names.
    fn note_given(&mut self, s: &Stmt) {
        let StmtKind::Expr(Expr::Call { name, args, .. }) = &s.kind else {
            return;
        };
        if let (crate::parser::GIVEN_MARK, [Expr::Var(n), ..], Some(Layer::Block { binds, .. })) =
            (name.as_str(), args.as_slice(), self.layers.last_mut())
        {
            if let Some(b) = binds.get_mut(n) {
                b.given = true;
            }
        }
    }

    fn statement(&mut self, s: &mut Stmt) -> Result<(), String> {
        match &mut s.kind {
            StmtKind::TypeDecl(_) => Ok(()),
            StmtKind::DefDecl(f) => self.func(f),
            StmtKind::Local { init, .. } => match init {
                Some(e) => self.expr(e),
                None => Ok(()),
            },
            StmtKind::Destructure { init, .. } => self.expr(init),
            StmtKind::Assign { name, op, value } => {
                self.expr(value)?;
                let place = match self.lookup(name) {
                    Hit::Leave => return Ok(()),
                    Hit::Captured(cap) if cap.kind != Kind::Thunk => {
                        *name = cap.field;
                        return Ok(());
                    }
                    Hit::Captured(cap) => read_capture(&cap),
                    Hit::Member(e) => e,
                };
                s.kind = StmtKind::PlaceAssign {
                    place,
                    op: *op,
                    value: std::mem::replace(value, Expr::Null),
                };
                Ok(())
            }
            StmtKind::PlaceAssign { place, value, .. } => {
                self.expr(place)?;
                self.expr(value)
            }
            StmtKind::Expr(e) => self.expr(e),
            StmtKind::If { cond, then, els } => {
                self.expr(cond)?;
                self.block(then)?;
                self.block(els)
            }
            StmtKind::While { cond, body } => {
                self.expr(cond)?;
                self.block(body)
            }
            StmtKind::Return(e) => match e {
                Some(e) => self.expr(e),
                None => Ok(()),
            },
        }
    }

    // ── expressions ─────────────────────────────────────────────────────────

    fn exprs(&mut self, es: &mut [Expr]) -> Result<(), String> {
        es.iter_mut().try_for_each(|e| self.expr(e))
    }

    fn arms(&mut self, arms: &mut [MatchArm]) -> Result<(), String> {
        for arm in arms {
            self.push_pattern(&arm.pat);
            if let Some(g) = &mut arm.guard {
                self.expr(g)?;
            }
            self.block(&mut arm.body)?;
            self.layers.pop();
        }
        Ok(())
    }

    /// `new name(args)`, completed with the captures `name` holds.
    fn construct(&mut self, name: &str, args: &mut Vec<Expr>) -> Result<(), String> {
        let is_outer = |a: &Expr| matches!(a, Expr::NamedArg { name, .. } if name == OUTER_ARG);
        let outer = args
            .iter()
            .position(is_outer)
            .map(|i| args.remove(i))
            .and_then(|a| match a {
                Expr::NamedArg { value, .. } => Some(*value),
                _ => None,
            });
        let mut supplied = Vec::new();
        for cap in self.caps.get(name).cloned().unwrap_or_default() {
            supplied.push(self.supply(&cap, outer.as_ref(), false)?);
        }
        if !supplied.is_empty() {
            args.push(Expr::Collection {
                targs: Vec::new(),
                ctor: CAPTURES.to_string(),
                elems: supplied,
            });
        }
        Ok(())
    }

    /// Whether `name` is a capturing case class, which is a function value
    /// through the `apply` Scala synthesizes for it.
    fn capturing_case(&self, name: &str) -> bool {
        self.class_shapes.get(name).is_some_and(|s| s.is_case) && self.capturing_creator(name)
    }

    /// Whether `name(…)` constructs a capturing class: a case class's `apply`,
    /// or Scala 3's creator application.
    fn capturing_creator(&self, name: &str) -> bool {
        self.caps.get(name).is_some_and(|c| !c.is_empty())
            && !self
                .object_shapes
                .get(name)
                .is_some_and(|o| o.members.contains("apply"))
    }

    fn expr(&mut self, e: &mut Expr) -> Result<(), String> {
        match e {
            Expr::Var(name) => {
                match self.lookup(name) {
                    Hit::Leave => {}
                    Hit::Captured(cap) => {
                        *e = read_capture(&cap);
                        return Ok(());
                    }
                    Hit::Member(m) => {
                        *e = m;
                        return Ok(());
                    }
                }
                // The companion of a capturing case class as a function value.
                if self.capturing_case(name) {
                    let name = name.clone();
                    let arity = self.arity(&name);
                    let params: Vec<String> = (0..arity).map(|i| format!("$p{i}")).collect();
                    let mut args = params.iter().cloned().map(Expr::Var).collect();
                    self.push_binds(Vec::new());
                    self.construct(&name, &mut args)?;
                    self.layers.pop();
                    *e = Expr::Lambda {
                        params,
                        body: Box::new(Expr::New {
                            name,
                            args,
                            line: 0,
                        }),
                        partial: false,
                    };
                }
                Ok(())
            }
            Expr::Call { name, args, line } => {
                self.exprs(args)?;
                match self.lookup(name) {
                    Hit::Leave => {
                        if self.capturing_creator(name) {
                            let (name, line) = (name.clone(), *line);
                            let mut args = std::mem::take(args);
                            self.construct(&name, &mut args)?;
                            *e = Expr::New { name, args, line };
                        }
                    }
                    Hit::Captured(cap) => match &cap.kind {
                        Kind::Value | Kind::Cell => *name = cap.field,
                        Kind::Thunk => {
                            let read = read_capture(&cap);
                            *e = if args.is_empty() {
                                read
                            } else {
                                call_method(read, "apply", std::mem::take(args))
                            };
                        }
                        Kind::Fun(params, sig) => {
                            let args = complete_args(params, sig, std::mem::take(args));
                            *e = call_method(Expr::Var(cap.field.clone()), "apply", args);
                        }
                    },
                    Hit::Member(m) => {
                        *e = match m {
                            Expr::Method { recv, name, .. } => Expr::Method {
                                recv,
                                name,
                                args: std::mem::take(args),
                                line: *line,
                            },
                            // The self alias applied: `self(i)`.
                            instance => call_method(instance, "apply", std::mem::take(args)),
                        };
                    }
                }
                Ok(())
            }
            Expr::New { name, args, .. } => {
                self.exprs(args)?;
                // An anonymous class is declared by the `new` that builds it.
                if name.starts_with("$anon") {
                    self.declared(name)?;
                }
                let name = name.clone();
                self.construct(&name, args)
            }
            Expr::Method {
                recv, name, args, ..
            } => {
                if let (Expr::Var(n), "apply") = (&**recv, name.as_str()) {
                    if self.capturing_case(n) && matches!(self.lookup(n), Hit::Leave) {
                        let mut call = Expr::Call {
                            name: n.clone(),
                            args: std::mem::take(args),
                            line: 0,
                        };
                        self.expr(&mut call)?;
                        *e = call;
                        return Ok(());
                    }
                }
                if let (Expr::Var(class), "this", []) = (&**recv, name.as_str(), args.as_slice()) {
                    let class = class.clone();
                    *e = self
                        .enclosing(&class, true)
                        .unwrap_or_else(|| Expr::Var("this".to_string()));
                    return Ok(());
                }
                self.expr(recv)?;
                self.exprs(args)
            }
            Expr::NamedArg { value, .. }
            | Expr::Throw { value, .. }
            | Expr::Format { value, .. }
            | Expr::Unary { rhs: value, .. } => self.expr(value),
            Expr::Binary { lhs, rhs, .. } => {
                self.expr(lhs)?;
                self.expr(rhs)
            }
            Expr::CompoundAssign { target, value, .. } => {
                self.expr(target)?;
                self.expr(value)
            }
            Expr::Println { arg, .. } => match arg {
                Some(a) => self.expr(a),
                None => Ok(()),
            },
            Expr::Copy { recv, updates, .. } => {
                self.expr(recv)?;
                updates.iter_mut().try_for_each(|(_, v)| self.expr(v))
            }
            Expr::If { cond, then, els } => {
                self.expr(cond)?;
                self.expr(then)?;
                match els {
                    Some(x) => self.expr(x),
                    None => Ok(()),
                }
            }
            Expr::Block(stmts) => self.block(stmts),
            Expr::Match { scrut, arms } => {
                self.expr(scrut)?;
                self.arms(arms)
            }
            Expr::Try {
                body,
                catches,
                finalizer,
            } => {
                self.block(body)?;
                self.arms(catches)?;
                match finalizer {
                    Some(f) => self.block(f),
                    None => Ok(()),
                }
            }
            Expr::ForYield { enums, body } | Expr::ForEach { enums, body } => {
                let depth = self.layers.len();
                let entry = self.entry_frame;
                // A generator over a collection turns the rest into closures.
                if enums.iter().any(|g| matches!(g, ForEnum::GenColl { .. })) {
                    self.entry_frame = false;
                }
                for g in enums.iter_mut() {
                    match g {
                        ForEnum::Gen {
                            name,
                            start,
                            end,
                            step,
                            ..
                        } => {
                            self.expr(start)?;
                            self.expr(end)?;
                            if let Some(s) = step {
                                self.expr(s)?;
                            }
                            self.push_binds(vec![(
                                name.clone(),
                                Kind::Value,
                                Some("Int".to_string()),
                            )]);
                        }
                        ForEnum::GenColl { pat, coll, .. } => {
                            self.expr(coll)?;
                            self.push_pattern(pat);
                        }
                        ForEnum::Guard(g) => self.expr(g)?,
                        ForEnum::Val { name, value } => {
                            self.expr(value)?;
                            let ty = binding_type(&None, Some(value));
                            self.push_binds(vec![(name.clone(), Kind::Value, ty)]);
                        }
                        ForEnum::ValPat { pat, value } => {
                            self.expr(value)?;
                            self.push_pattern(pat);
                        }
                    }
                }
                self.expr(body)?;
                self.layers.truncate(depth);
                self.entry_frame = entry;
                Ok(())
            }
            Expr::Lambda { params, body, .. } => {
                let entry = std::mem::replace(&mut self.entry_frame, false);
                self.push_binds(
                    params
                        .iter()
                        .map(|p| (p.clone(), Kind::Value, None))
                        .collect(),
                );
                self.expr(body)?;
                self.layers.pop();
                self.entry_frame = entry;
                Ok(())
            }
            Expr::Tuple(elems) | Expr::Collection { elems, .. } => self.exprs(elems),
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

    fn arity(&self, class: &str) -> usize {
        self.classes
            .get(class)
            .or_else(|| self.done_classes.get(class))
            .map_or(0, |c| c.params.len())
    }
}

/// The class an auxiliary constructor's function (`Class$this$N`) builds.
fn aux_ctor_class(func: &str) -> Option<&str> {
    func.rsplit_once("$this$").map(|(class, _)| class)
}

/// A read of capture `cap` inside the class that holds it.
fn read_capture(cap: &Cap) -> Expr {
    let field = Expr::Var(cap.field.clone());
    match cap.kind {
        Kind::Thunk => call_method(field, "apply", Vec::new()),
        _ => field,
    }
}

/// The local `def name(params)` as a function of its written parameters; an
/// implicit clause is supplied where the function is built.
fn fun_value(name: &str, params: &[String], sig: &[ParamSig]) -> Expr {
    let explicit: Vec<String> = params
        .iter()
        .zip(sig)
        .filter(|(_, s)| !s.implicit_clause)
        .map(|(p, _)| p.clone())
        .collect();
    let args = params
        .iter()
        .zip(sig)
        .filter(|(_, s)| !s.implicit_clause)
        .map(|(p, s)| {
            let v = Expr::Var(p.clone());
            if s.vararg {
                Expr::Collection {
                    targs: Vec::new(),
                    ctor: crate::parser::SPREAD.to_string(),
                    elems: vec![v],
                }
            } else {
                v
            }
        })
        .collect();
    Expr::Lambda {
        params: explicit,
        body: Box::new(Expr::Call {
            name: name.to_string(),
            args,
            line: 0,
        }),
        partial: false,
    }
}

/// The positional arguments of a call to a captured local `def`: a function
/// value has neither names, defaults nor repeated parameters of its own.
fn complete_args(params: &[String], sig: &[ParamSig], args: Vec<Expr>) -> Vec<Expr> {
    let sig: Vec<(&String, &ParamSig)> = params
        .iter()
        .zip(sig)
        .filter(|(_, s)| !s.implicit_clause)
        .collect();
    let mut slots: Vec<Option<Expr>> = vec![None; sig.len()];
    let mut rest = Vec::new();
    let mut next = 0;
    for a in args {
        match a {
            Expr::NamedArg { name, value } => {
                if let Some(i) = sig.iter().position(|(p, _)| **p == name) {
                    slots[i] = Some(*value);
                }
            }
            a if sig.get(next).map_or(true, |(_, s)| s.vararg) => rest.push(a),
            a => {
                slots[next] = Some(a);
                next += 1;
            }
        }
    }
    if sig.last().is_some_and(|(_, s)| s.vararg) {
        let seq = match rest.as_mut_slice() {
            [Expr::Collection { ctor, elems, .. }]
                if ctor == crate::parser::SPREAD && elems.len() == 1 =>
            {
                elems.remove(0)
            }
            _ => Expr::Collection {
                targs: Vec::new(),
                ctor: "ArraySeq".to_string(),
                elems: rest,
            },
        };
        if let Some(last) = slots.last_mut() {
            *last = Some(seq);
        }
    } else {
        slots.extend(rest.into_iter().map(Some));
    }
    slots
        .into_iter()
        .enumerate()
        .filter_map(|(i, a)| a.or_else(|| sig.get(i).and_then(|(_, s)| s.default.clone())))
        .collect()
}
