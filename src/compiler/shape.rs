//! Static types as far as integer width needs them.
//!
//! Scala's `Int` wraps at 32 bits and its `Long` at 64, and both are one `i64`
//! here, so arithmetic is narrowed where its type is known to be `Int`. The
//! SHAPE of an expression is its static type as text (`List[(String,Int)]`),
//! followed through collection methods, lambda parameters, pattern variables
//! and the results of `def`s that declare none. It answers `None` rather than
//! guess: an unproven width is not narrowed.
//!
//! A shape decides widths only. Dispatch, extension lookup and implicit
//! resolution read [`Compiler::static_type_name`], which knows less and is not
//! widened by this.

use super::*;
use std::borrow::Cow;

/// The type of an expression that does not return (`throw`).
const NOTHING: &str = "Nothing";

const SEQUENCES: &[&str] = &[
    "List",
    "Seq",
    "Vector",
    "Array",
    "IndexedSeq",
    "ArraySeq",
    "Set",
    "HashSet",
    "SortedSet",
    "TreeSet",
    "ListBuffer",
    "ArrayBuffer",
    "Buffer",
    "Iterable",
    "Iterator",
    "LazyList",
    "Queue",
    "Stack",
    "ArrayDeque",
    "PriorityQueue",
];

const MAPS: &[&str] = &[
    "Map",
    "SortedMap",
    "TreeMap",
    "HashMap",
    "ListMap",
    "LinkedHashMap",
    "VectorMap",
];

/// The library's case classes of one field, which [`Compiler::classes`] holds
/// with the program's own.
const WRAPPERS: &[&str] = &["Some", "Success", "Failure", "Right", "Left"];

/// Combinators answering a collection of the receiver's own type.
const SAME_TYPE: &[&str] = &[
    "filter",
    "filterNot",
    "withFilter",
    "take",
    "drop",
    "takeRight",
    "dropRight",
    "takeWhile",
    "dropWhile",
    "slice",
    "sortBy",
    "sortWith",
    "sorted",
    "reverse",
    "distinct",
    "distinctBy",
    "tail",
    "init",
    "tapEach",
    "diff",
    "intersect",
    "clone",
    "withDefaultValue",
    "withDefault",
];

/// The unqualified head and the type arguments of a type's text; a tuple's
/// head is empty.
pub(crate) fn parts(ty: &str) -> (&str, Vec<&str>) {
    if let Some(inner) = ty.strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
        return ("", split_type_args(inner));
    }
    match ty.split_once('[') {
        Some((head, rest)) => (
            simple_type_name_of(head),
            split_type_args(rest.strip_suffix(']').unwrap_or(rest)),
        ),
        None => (ty, Vec::new()),
    }
}

/// The parameter and result types of a function type.
pub(crate) fn function_parts(ty: &str) -> Option<(Vec<&str>, &str)> {
    let mut depth = 0i32;
    for (i, c) in ty.char_indices() {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth -= 1,
            '=' if depth == 0 && ty[i..].starts_with("=>") => {
                let params = match ty[..i].strip_prefix('(').and_then(|t| t.strip_suffix(')')) {
                    Some(inner) => split_type_args(inner),
                    None => vec![&ty[..i]],
                };
                return Some((params, &ty[i + 2..]));
            }
            _ => {}
        }
    }
    None
}

/// The type both `a` and `b` have, a branch that does not return having any.
fn join(a: Option<String>, b: Option<String>) -> Option<String> {
    let (a, b) = (a?, b?);
    if a == NOTHING {
        return Some(b);
    }
    (b == NOTHING || a == b).then_some(a)
}

/// The type all the branches have, each given with its own, after
/// [`harmonize`] has converted the constants among them.
fn join_all(branches: Vec<(&Expr, Option<String>)>) -> Option<String> {
    let same = branches.iter().map(|(_, t)| t.clone()).reduce(join)?;
    same.or_else(|| harmonize::harmonic_type(branches.into_iter()))
}

/// The type of an arithmetic operation on two numeric types.
fn promote(a: &str, b: &str) -> Option<String> {
    let rank = |t: &str| match t {
        "Int" | "Char" | "Short" | "Byte" => Some(0),
        "Long" => Some(1),
        "Float" => Some(2),
        "Double" => Some(3),
        _ => None,
    };
    let widest = rank(a)?.max(rank(b)?);
    Some(["Int", "Long", "Float", "Double"][widest].to_string())
}

impl Compiler {
    /// The static type of `e`, `None` where it is not proven.
    pub(super) fn shape(&self, e: &Expr) -> Option<String> {
        self.on_chain(e, |l| &mut l.shape, || self.shape_of(e))
    }

    fn shape_of(&self, e: &Expr) -> Option<String> {
        let found = match e {
            Expr::Var(n) => return self.name_shape(n),
            Expr::Tuple(xs) if xs.len() > 1 => {
                let parts: Option<Vec<String>> = xs.iter().map(|x| self.shape(x)).collect();
                return parts.map(|p| format!("({})", p.join(",")));
            }
            Expr::Block(stmts) => return self.block_shape(stmts),
            Expr::If { then, els, .. } => {
                let els = els.as_deref()?;
                return join_all(vec![(then, self.shape(then)), (els, self.shape(els))]);
            }
            Expr::Match { scrut, arms } => {
                return self.arms_shape(None, self.shape(scrut), arms);
            }
            Expr::Try { body, catches, .. } => {
                return self.arms_shape(Some(body), None, catches);
            }
            Expr::Throw { .. } => return Some(NOTHING.to_string()),
            Expr::ForYield { enums, body } => {
                return self.shape(&desugar_for(enums, body, true));
            }
            Expr::Unary {
                op: UnOp::Neg | UnOp::Complement,
                rhs,
            } => self.shape(rhs).and_then(|t| promote(&t, "Int")),
            Expr::Binary { op, lhs, rhs } => match op {
                BinOp::Add | BinOp::Sub | BinOp::Mul | BinOp::Div | BinOp::Mod => {
                    match (self.shape(lhs), self.shape(rhs)) {
                        (Some(l), Some(r)) => promote(&l, &r),
                        _ => None,
                    }
                }
                BinOp::Cons => self
                    .shape(rhs)
                    .filter(|r| self.element(r) == self.shape(lhs)),
                _ => None,
            },
            Expr::Method {
                recv, name, args, ..
            } => self.method_shape(recv, name, args),
            Expr::Call { name, args, .. } if name == crate::parser::TYPED => {
                match args.as_slice() {
                    // A literal's parameters are written; its result is its body's.
                    [f @ Expr::Lambda { .. }, Expr::Str(ty)] => {
                        let ty = normalize_type(ty);
                        let (params, _) = function_parts(&ty)?;
                        let params: Vec<String> = params.iter().map(|t| t.to_string()).collect();
                        self.lambda_shape(f, &params)
                            .map(|r| format!("({})=>{r}", params.join(",")))
                    }
                    _ => None,
                }
            }
            Expr::Call { name, args, .. } if name == crate::parser::NEW_ARRAY => {
                match args.as_slice() {
                    [_, Expr::Str(ty)] => Some(normalize_type(&format!("Array[{ty}]"))),
                    _ => None,
                }
            }
            Expr::Call { name, .. } if name == crate::parser::TYPE_APPLY => {
                return self.typed_call_result(e).map(|t| normalize_type(&t));
            }
            Expr::Call { name, args, .. } => self.call_shape(name, args),
            Expr::New { name, args, .. } => return self.instance_shape(name, args),
            Expr::Collection { ctor, elems, targs } if targs.is_empty() => {
                self.literal_shape(ctor, elems)
            }
            Expr::Collection { ctor, targs, .. } => {
                let head = simple_type_name_of(ctor);
                (SEQUENCES.contains(&head) || MAPS.contains(&head))
                    .then(|| normalize_type(&format!("{head}[{}]", targs.join(","))))
            }
            _ => None,
        };
        found.or_else(|| self.static_type_name(e).map(|t| normalize_type(&t)))
    }

    /// What a bare name stands for: a binding, or a `def` with no parameters.
    fn name_shape(&self, name: &str) -> Option<String> {
        let inner = self.analysed_param(name);
        let bound = inner.as_ref().or_else(|| self.widths.get(name));
        match bound {
            Some(w) => w
                .shape
                .clone()
                .or_else(|| w.ty.clone())
                .or_else(|| w.num.name().map(str::to_string)),
            None if self.vals.contains_key(name) => None,
            None => self.call_shape(name, &[]),
        }
    }

    /// A block's type is its last expression's, read with its own bindings.
    fn block_shape(&self, stmts: &[Stmt]) -> Option<String> {
        let (last, init) = stmts.split_last()?;
        let mark = self.body_params.borrow().len();
        self.push_locals(init);
        let shape = match &last.kind {
            StmtKind::Expr(e) => self.shape(e),
            StmtKind::If { then, els, .. } if !els.is_empty() => {
                let branches = [Expr::Block(then.clone()), Expr::Block(els.clone())];
                join_all(branches.iter().map(|b| (b, self.shape(b))).collect())
            }
            _ => None,
        };
        self.body_params.borrow_mut().truncate(mark);
        shape
    }

    /// Record the types of the bindings `stmts` declare, for what follows them.
    pub(super) fn push_locals(&self, stmts: &[Stmt]) {
        for s in stmts {
            let bound = match &s.kind {
                StmtKind::Local { name, ty, init, .. } => {
                    vec![(name.clone(), self.local_shape(ty.as_deref(), init.as_ref()))]
                }
                StmtKind::Destructure { pat, init } => {
                    self.binder_shapes(pat, self.shape(init).as_deref())
                }
                _ => continue,
            };
            self.push_shapes(bound);
        }
    }

    /// The type of a binding, from its annotation or else its initializer.
    pub(super) fn local_shape(&self, ty: Option<&str>, init: Option<&Expr>) -> Option<String> {
        match ty {
            Some(t) => Some(normalize_type(t)),
            None => self.shape(init?),
        }
    }

    /// The type of a `match` on a scrutinee of type `scrut`, or of a `try` with
    /// the body `body`.
    fn arms_shape(
        &self,
        body: Option<&Vec<Stmt>>,
        scrut: Option<String>,
        arms: &[MatchArm],
    ) -> Option<String> {
        let blocks: Vec<Expr> = body
            .into_iter()
            .chain(arms.iter().map(|arm| &arm.body))
            .map(|b| Expr::Block(b.clone()))
            .collect();
        let bodies = blocks
            .iter()
            .zip(body.map(|_| None).into_iter().chain(arms.iter().map(Some)));
        join_all(
            bodies
                .map(|(block, arm)| {
                    let mark = self.body_params.borrow().len();
                    if let Some(arm) = arm {
                        self.push_shapes(self.binder_shapes(&arm.pat, scrut.as_deref()));
                    }
                    let shape = self.shape(block);
                    self.body_params.borrow_mut().truncate(mark);
                    (block, shape)
                })
                .collect(),
        )
    }

    pub(super) fn push_shapes(&self, bound: Vec<(String, Option<String>)>) {
        let bound = bound.into_iter().map(|(n, s)| (n, self.shape_width(s)));
        self.body_params.borrow_mut().extend(bound);
    }

    /// The widths a binding of type `shape` has.
    pub(super) fn shape_width(&self, shape: Option<String>) -> Width {
        let num = |t: Option<&str>| t.map_or(NumTy::Unknown, declared_width);
        Width {
            num: num(shape.as_deref()),
            elem: num(shape.as_deref().and_then(|s| self.element(s)).as_deref()),
            shape,
            ..Width::default()
        }
    }

    /// The type of one element of a collection type: a `Map`'s is a pair, an
    /// `Either`'s its right side.
    pub(super) fn element(&self, ty: &str) -> Option<String> {
        let (head, args) = parts(ty);
        if self.classes.contains_key(head) {
            return None;
        }
        Some(match (head, args.as_slice()) {
            ("Range", []) => "Int".to_string(),
            ("String", []) => "Char".to_string(),
            ("Option" | "Some" | "Try" | "Success" | "Future" | "NumericRange", [t]) => {
                t.to_string()
            }
            ("Either" | "Right" | "Left", [_, r]) => r.to_string(),
            (_, [t]) if SEQUENCES.contains(&head) => t.to_string(),
            (_, [k, v]) if MAPS.contains(&head) => format!("({k},{v})"),
            _ => return None,
        })
    }

    /// The names a pattern binds, in order, with the type each takes from a
    /// scrutinee of type `ty`.
    pub(super) fn binder_shapes(
        &self,
        pat: &Pattern,
        ty: Option<&str>,
    ) -> Vec<(String, Option<String>)> {
        let own = || ty.map(str::to_string);
        let elem = || ty.and_then(|t| self.element(t));
        let each = |pats: &[Pattern], tys: &dyn Fn(usize) -> Option<String>| {
            pats.iter()
                .enumerate()
                .flat_map(|(i, p)| self.binder_shapes(p, tys(i).as_deref()))
                .collect()
        };
        match pat {
            Pattern::Bind(name) | Pattern::Rest(Some(name)) => vec![(name.clone(), own())],
            Pattern::Typed { name, ty } => vec![(name.clone(), Some(normalize_type(ty)))],
            Pattern::At { name, pat } => {
                let mut out = vec![(name.clone(), own())];
                out.extend(self.binder_shapes(pat, ty));
                out
            }
            Pattern::Alt(alts) => each(alts, &|_| own()),
            Pattern::Cons(head, tail) => {
                let mut out = self.binder_shapes(head, elem().as_deref());
                out.extend(self.binder_shapes(tail, ty));
                out
            }
            Pattern::Tuple(pats) => each(pats, &|i| {
                let (head, args) = parts(ty?);
                (head.is_empty() && args.len() == pats.len()).then(|| args[i].to_string())
            }),
            Pattern::Constructor { name, elems } => match name.as_str() {
                _ if self.classes.contains_key(name) && !WRAPPERS.contains(&name.as_str()) => {
                    let fields = &self.classes[name].field_names;
                    // The pattern's own class, at the scrutinee's type
                    // arguments when it is that class.
                    let class = ty.filter(|t| base_type(t) == *name).unwrap_or(name);
                    each(elems, &|i| self.component_type(class, fields.get(i)?))
                }
                "Some" | "Success" | "Right" => each(elems, &|_| elem()),
                "Left" => each(elems, &|_| match parts(ty?) {
                    ("Either" | "Left", args) => args.first().map(|t| t.to_string()),
                    _ => None,
                }),
                "+:" => each(elems, &|i| if i == 0 { elem() } else { own() }),
                ":+" => each(elems, &|i| if i == 1 { elem() } else { own() }),
                _ if SEQUENCES.contains(&name.as_str()) => each(elems, &|i| match elems[i] {
                    Pattern::Rest(_) => own(),
                    _ => elem(),
                }),
                _ => each(elems, &|_| None),
            },
            Pattern::Wildcard | Pattern::Literal(_) | Pattern::Stable(_) | Pattern::Rest(None) => {
                Vec::new()
            }
        }
    }

    /// Record the types of the variables `pat` is about to bind.
    pub(super) fn bind_shapes(&mut self, pat: &Pattern, scrut: Option<&str>) {
        for (name, shape) in self.binder_shapes(pat, scrut) {
            let width = self.shape_width(shape);
            self.widths.insert(name, width);
        }
    }

    fn call_shape(&self, name: &str, args: &[Expr]) -> Option<String> {
        if let Some(t) = self.def_result(name, args) {
            return Some(t);
        }
        if self.func_sig.contains_key(name) {
            return None;
        }
        if self.sibling_key(name).is_some() {
            return self.member_result(&self.enclosing_type()?, name, args);
        }
        if args.is_empty() {
            let owner = self.current_object.as_ref()?;
            return self.member_shape(owner, name);
        }
        if self.classes.contains_key(name) && !WRAPPERS.contains(&name) {
            return self.instance_shape(name, args);
        }
        // A binding applied: a function's result, or an element.
        if self.vals.contains_key(name) || self.widths.contains_key(name) {
            return self.applied(&self.name_shape(name)?);
        }
        self.wrapped(name, args)
    }

    /// The type of an instance of the class `name` constructed from `args`, its
    /// type arguments inferred from them: `Cell(1)` is a `Cell[Int]`.
    fn instance_shape(&self, name: &str, args: &[Expr]) -> Option<String> {
        if !self.classes.contains_key(name) {
            return None;
        }
        let tparams = self.class_tparams.get(name).map_or(&[][..], Vec::as_slice);
        if tparams.is_empty() {
            return Some(name.to_string());
        }
        let types = self.class_param_tys.get(name)?;
        let args = &in_order(&self.classes[name].field_names, args)?;
        let subst = self.solve(tparams, types.iter().cloned(), args)?;
        closed(&format!("{name}[{}]", tparams.join(",")), tparams, &subst)
    }

    /// The types `vars` stand for in a call whose parameters have the types
    /// `params`. `None` when two arguments disagree about one, which Scala
    /// settles by a type this does not work out.
    ///
    /// The arguments are read left to right, as the clauses of a call are
    /// typed: in `box.fold(1L)(_ + _)` the seed settles the type the function's
    /// parameter has.
    pub(super) fn solve(
        &self,
        vars: &[String],
        params: impl Iterator<Item = Option<String>>,
        args: &[Expr],
    ) -> Option<Vec<(String, String)>> {
        let mut subst = Vec::new();
        for (ty, arg) in params.zip(args) {
            let Some(ty) = ty else { continue };
            if matches!(arg, Expr::NamedArg { .. }) {
                return None;
            }
            let ty = substitute_type(&normalize_type(&ty), &subst);
            if !is_open(&ty, vars) {
                continue;
            }
            let found = match (arg, function_parts(&ty)) {
                (Expr::Lambda { .. }, Some((inputs, _)))
                    if inputs.iter().any(|t| is_open(t, vars)) =>
                {
                    None
                }
                (Expr::Lambda { .. }, Some((inputs, result))) => {
                    let inputs: Vec<String> = inputs.iter().map(|t| t.to_string()).collect();
                    self.lambda_shape(arg, &inputs)
                        .map(|t| (result.to_string(), t))
                }
                _ => self.shape(arg).map(|t| (ty.clone(), seen_as(&t, &ty))),
            };
            let Some((pattern, actual)) = found else {
                continue;
            };
            // An empty collection or a `throw` settles nothing.
            if type_words(&actual).iter().any(|w| w == NOTHING) || actual.contains('?') {
                continue;
            }
            let bound = subst.len();
            if !unify_type(&pattern, &actual, vars, &mut subst) {
                // Two heads that differ only leave the variable open; two types
                // for one variable conflict.
                if subst.len() == bound && vars.contains(&pattern) {
                    return None;
                }
                subst.truncate(bound);
            }
        }
        Some(subst)
    }

    /// The type of a call on the member `name`, its type declared or inferred,
    /// with `args` on a receiver of type `recv`.
    fn member_result(&self, recv: &str, name: &str, args: &[Expr]) -> Option<String> {
        let (owner, key, ret) = self.owners(parts(recv).0)?.into_iter().find_map(|o| {
            let key = method_sub_name(o, name);
            let declared = self.func_ret_ty.get(&key).map(|t| normalize_type(t));
            let ret = declared.or_else(|| self.inferred_ret.get(&key).cloned())?;
            Some((o, key, ret))
        })?;
        let mut vars = self.class_tparams.get(owner).cloned().unwrap_or_default();
        let own = self.func_type_params.get(&key).cloned().unwrap_or_default();
        vars.extend(own.iter().cloned());
        if !is_open(&ret, &vars) {
            return Some(ret);
        }
        let mut subst = self.receiver_types(recv, owner);
        if is_open(&ret, &own) {
            let solved = self.solve(&own, self.member_params(&key, &subst)?, args)?;
            subst.extend(solved);
        }
        closed(&ret, &vars, &subst)
    }

    /// The declared parameter types of the member `key`, its owner's type
    /// parameters standing for what `known` says.
    fn member_params<'a>(
        &'a self,
        key: &str,
        known: &'a [(String, String)],
    ) -> Option<impl Iterator<Item = Option<String>> + 'a> {
        let (_, sig, _) = self.func_sig.get(key)?;
        let of = |p: &ParamSig| p.ty.as_deref().map(|t| substitute_type(t, known));
        Some(sig.iter().map(of))
    }

    /// The type `this` has in the body of the type `name`: `Cell[A]`.
    pub(super) fn self_type(&self, name: &str) -> String {
        match self.class_tparams.get(name).filter(|t| !t.is_empty()) {
            Some(t) => format!("{name}[{}]", t.join(",")),
            None => name.to_string(),
        }
    }

    /// What the type parameters of `owner`, a supertype of the type `recv`,
    /// stand for on a receiver of that type: nothing where the `extends`
    /// clauses between them do not say.
    fn receiver_types(&self, recv: &str, owner: &str) -> Vec<(String, String)> {
        let (head, args) = parts(recv);
        let tparams = self.class_tparams.get(head).map_or(&[][..], Vec::as_slice);
        if args.len() != tparams.len() {
            return Vec::new();
        }
        let args = args.into_iter().map(str::to_string);
        let known: Vec<(String, String)> = tparams.iter().cloned().zip(args).collect();
        if head == owner {
            return known;
        }
        let parents = self.parent_types.get(head).into_iter().flatten();
        parents
            .map(|p| self.receiver_types(&substitute_type(&normalize_type(p), &known), owner))
            .find(|found| !found.is_empty())
            .unwrap_or_default()
    }

    /// The type `name` and its supertypes, in the order a member is looked up.
    pub(super) fn owners<'a>(&'a self, name: &'a str) -> Option<Vec<&'a str>> {
        let supers = match self.classes.get(name) {
            Some(c) => &c.supers,
            None => &self.objects.get(name)?.supers,
        };
        let supers = supers.iter().map(String::as_str);
        Some(std::iter::once(name).chain(supers).collect())
    }

    /// `args` of a call on a member of the program, each function literal with
    /// the type its parameter declares: in `cell.update(_ + 1)` on a
    /// `Cell[Int]` the literal is an `Int => Int`. `None` when there is none to
    /// type. `recv` is the receiver's type, or the class of `this`.
    pub(super) fn member_literals(
        &self,
        recv: &str,
        name: &str,
        args: &[Expr],
    ) -> Option<Vec<Expr>> {
        if !args.iter().any(|a| matches!(a, Expr::Lambda { .. })) {
            return None;
        }
        let (key, owner) = self.owners(parts(recv).0)?.into_iter().find_map(|o| {
            let key = method_sub_name(o, name);
            self.func_sig.contains_key(&key).then_some((key, o))
        })?;
        let (_, sig, _) = &self.func_sig[&key];
        let own = self
            .func_type_params
            .get(&key)
            .map_or(&[][..], Vec::as_slice);
        let known = self.receiver_types(recv, owner);
        let mut subst = self.solve(own, self.member_params(&key, &known)?, args)?;
        subst.extend(known);
        let typed = args.iter().enumerate().map(|(i, a)| match sig.get(i) {
            Some(p) if !p.by_name && !p.vararg => {
                let ty = p.ty.as_deref().map(|t| substitute_type(t, &subst));
                typed_literal(a, ty.as_deref())
            }
            _ => a.clone(),
        });
        Some(typed.collect())
    }

    /// `args` of a member that stores them in the mutable collection or array
    /// `recv`, as its elements are typed: `1` is a `Double` in `buf += 1` on an
    /// `ArrayBuffer[Double]`. `None` when nothing changes.
    pub(super) fn stored(&self, recv: &Expr, name: &str, args: &[Expr]) -> Option<Vec<Expr>> {
        // How many of the arguments say where rather than what.
        let places = match name {
            "+=" | "addOne" | "append" | "prepend" | "enqueue" | "push" | "+=:" => 0,
            "update" | "put" | "insert" | "getOrElseUpdate" => 1,
            _ => return None,
        };
        let recv = self.shape(recv)?;
        let (head, targs) = parts(&recv);
        let elem = match targs.as_slice() {
            [k, v] if places == 0 => format!("({k},{v})"),
            [_, t] | [t] => t.to_string(),
            _ => return None,
        };
        if self.classes.contains_key(head) || !is_wide(&elem) {
            return None;
        }
        let typed = args.iter().enumerate().map(|(i, a)| match i < places {
            true => a.clone(),
            false => expect(a.clone(), &elem),
        });
        Some(typed.collect())
    }

    /// `Some(x)`, `Try(x)`, `Right(x)`, ….
    fn wrapped(&self, name: &str, args: &[Expr]) -> Option<String> {
        let [arg] = args else {
            return None;
        };
        // A `Try` of any type at all.
        if name == "Failure" {
            return Some(NOTHING.to_string());
        }
        let arg = self.shape(arg)?;
        Some(match name {
            "Some" | "Option" => format!("Option[{arg}]"),
            "Try" | "Success" => format!("Try[{arg}]"),
            "Right" => format!("Either[?,{arg}]"),
            "Left" => format!("Either[{arg},?]"),
            _ => return None,
        })
    }

    /// The type of `f(x)` where `f` is a value of type `ty`.
    fn applied(&self, ty: &str) -> Option<String> {
        if let Some((_, result)) = function_parts(ty) {
            return Some(result.to_string());
        }
        match parts(ty) {
            (head, args) if MAPS.contains(&head) && args.len() == 2 => Some(args[1].to_string()),
            ("Option" | "Try" | "Either", _) => None,
            _ => self.element(ty),
        }
    }

    /// The result type of the `def` `name` called with `args`.
    fn def_result(&self, name: &str, args: &[Expr]) -> Option<String> {
        let declared = self.func_ret_ty.get(name).map(|t| normalize_type(t));
        let ret = declared.or_else(|| self.inferred_ret.get(name).cloned())?;
        let vars = self
            .func_type_params
            .get(name)
            .map_or(&[][..], Vec::as_slice);
        if !is_open(&ret, vars) {
            return Some(ret);
        }
        let (params, sig, _) = self.func_sig.get(name)?;
        let args = &in_order(params, args)?;
        let subst = self.solve(vars, sig.iter().map(|p| p.ty.clone()), args)?;
        closed(&ret, vars, &subst)
    }

    /// The type of the member `name` of `owner` in the body of `owner`.
    pub(super) fn member_shape(&self, owner: &str, name: &str) -> Option<String> {
        self.member_result(&self.self_type(owner), name, &[])
    }

    fn literal_shape(&self, ctor: &str, elems: &[Expr]) -> Option<String> {
        let head = simple_type_name_of(ctor);
        let elem = join_all(elems.iter().map(|x| (x, self.shape(x))).collect())?;
        if MAPS.contains(&head) {
            let (tuple, kv) = parts(&elem);
            return (tuple.is_empty() && kv.len() == 2)
                .then(|| format!("{head}[{},{}]", kv[0], kv[1]));
        }
        SEQUENCES.contains(&head).then(|| format!("{head}[{elem}]"))
    }

    fn method_shape(&self, recv: &Expr, name: &str, args: &[Expr]) -> Option<String> {
        if let Expr::Var(owner) = recv {
            let owner = self.companions.get(owner).unwrap_or(owner);
            if self.objects.contains_key(owner) {
                return self.member_result(owner, name, args);
            }
        }
        if let Some(t) = self.factory_shape(recv, name, args) {
            return Some(t);
        }
        let joined = self.constructed_with(recv, name, args);
        if let Some(call) = joined.or_else(|| self.uncurry(recv, name, args, 0)) {
            return self.shape(&call);
        }
        if mutable_module(recv) {
            return self.literal_shape(mutable_ctor(name)?, args);
        }
        if is_package_path(recv, &["scala", "util"]) || is_package_path(recv, &["util"]) {
            return self.wrapped(name, args);
        }
        let rt = self.shape(recv)?;
        if args.is_empty() {
            if let Some(t) = self.component_type(&rt, name) {
                return Some(t);
            }
        }
        let (head, targs) = parts(&rt);
        if self.classes.contains_key(head) {
            return self.member_result(&rt, name, args);
        }
        if let Some(t) = self.scalar_shape(&rt, name, args) {
            return Some(t);
        }
        if name == "apply" && args.len() == 1 {
            return self.applied(&rt);
        }
        let elem = self.element(&rt)?;
        let option = matches!(head, "Option" | "Some");
        let map = MAPS.contains(&head) && targs.len() == 2;
        // A collection like the receiver holding `t`s.
        let of = |t: String| match head {
            "Either" | "Right" | "Left" => format!("Either[{},{t}]", targs[0]),
            "Some" => format!("Option[{t}]"),
            "Range" | "String" | "NumericRange" => format!("IndexedSeq[{t}]"),
            _ if map => match parts(&t) {
                ("", kv) if kv.len() == 2 => format!("{head}[{},{}]", kv[0], kv[1]),
                _ => format!("Iterable[{t}]"),
            },
            _ => format!("{head}[{t}]"),
        };
        let params = self.param_shapes(recv, name, args);
        let body = |f: &Expr| self.lambda_shape(f, &params);
        Some(match (name, args) {
            ("values", []) if map => format!("Iterable[{}]", targs[1]),
            ("keys" | "keySet" | "keysIterator", []) if map => format!("Iterable[{}]", targs[0]),
            ("get", [_]) if map => format!("Option[{}]", targs[1]),
            ("getOrElse", [_, other]) if map => {
                join(Some(targs[1].to_string()), self.shape(other))?
            }
            ("mapValues", [f]) if map => {
                let params = [targs[1].to_string()];
                format!("Map[{},{}]", targs[0], self.lambda_shape(f, &params)?)
            }
            ("updated", [_, _]) | ("view" | "to", _) | ("result", []) => rt.clone(),
            ("getOrElse", [other]) => join(Some(elem), self.shape(other))?,
            ("orElse", [other]) => join(Some(rt.clone()), self.shape(other))?,
            _ if SAME_TYPE.contains(&name) => rt.clone(),
            (
                "head" | "last" | "max" | "min" | "maxBy" | "minBy" | "get" | "next" | "dequeue"
                | "pop" | "top" | "reduce" | "reduceLeft" | "reduceRight",
                _,
            ) => elem,
            ("sum" | "product", []) => promote(&elem, &elem).filter(|t| *t == elem)?,
            (
                "headOption" | "lastOption" | "find" | "maxOption" | "minOption" | "reduceOption"
                | "maxByOption" | "minByOption" | "toOption",
                _,
            ) => format!("Option[{elem}]"),
            ("map", [f]) => of(body(f)?),
            ("collect", [f]) => of(body(f)?),
            ("flatMap", [f]) => of(self.element(&body(f)?)?),
            ("flatten", []) => of(self.element(&elem)?),
            ("foldLeft" | "foldRight", [seed, _]) => self.shape(seed)?,
            ("fold", [seed, f]) if option => join(self.shape(seed), body(f))?,
            ("fold", [f, g]) if matches!(head, "Either") => {
                join(self.lambda_shape(f, &[targs[0].to_string()]), body(g))?
            }
            ("fold", [seed, _]) if !matches!(head, "Either" | "Try") => {
                join(self.shape(seed), Some(elem))?
            }
            ("scanLeft" | "scanRight", [seed, _]) => of(self.shape(seed)?),
            ("zip", [other]) => of(format!("({elem},{})", self.element(&self.shape(other)?)?)),
            ("zipWithIndex", []) => of(format!("({elem},Int)")),
            ("groupBy", [f]) => format!("Map[{},{rt}]", body(f)?),
            ("partition" | "span" | "splitAt", [_]) => format!("({rt},{rt})"),
            ("grouped" | "sliding", _) | ("tails" | "inits", []) => format!("Iterator[{rt}]"),
            ("toList" | "toSeq" | "toVector" | "toArray" | "toSet" | "toBuffer", []) => {
                format!("{}[{elem}]", &name[2..])
            }
            ("toIndexedSeq", []) => format!("IndexedSeq[{elem}]"),
            ("iterator" | "reverseIterator", []) => format!("Iterator[{elem}]"),
            ("toMap", []) => match parts(&elem) {
                ("", kv) if kv.len() == 2 => format!("Map[{},{}]", kv[0], kv[1]),
                _ => return None,
            },
            ("++" | ":::", [other]) => join(Some(rt.clone()), self.shape(other))?,
            (":+" | "+:", [x]) if self.shape(x).as_ref() == Some(&elem) => rt.clone(),
            _ => return None,
        })
    }

    /// The result of a member of a numeric type or of `String`.
    fn scalar_shape(&self, rt: &str, name: &str, args: &[Expr]) -> Option<String> {
        if rt == "String" {
            return match name {
                "toInt" => Some("Int".to_string()),
                "toLong" => Some("Long".to_string()),
                "toDouble" => Some("Double".to_string()),
                "charAt" | "apply" => Some("Char".to_string()),
                _ => None,
            };
        }
        let own = promote(rt, "Int")?;
        Some(match (name, args) {
            ("+" | "-" | "*" | "/" | "%" | "max" | "min" | "&" | "|" | "^", [x]) => {
                promote(rt, &self.shape(x)?)?
            }
            ("<<" | ">>" | ">>>", [_]) | ("abs" | "unary_-" | "unary_~", []) => own,
            ("toInt" | "asDigit", []) => "Int".to_string(),
            ("toLong" | "toDouble" | "toFloat" | "toChar", []) => name[2..].to_string(),
            ("to" | "until", [x]) if own == "Int" && rt != "Char" => {
                (promote(rt, &self.shape(x)?)? == "Int").then(|| "Range".to_string())?
            }
            _ => return None,
        })
    }

    /// The companion, name, first and last argument of a factory call such as
    /// `List.fill(n)(x)`, whose two clauses may arrive as one, and how many
    /// arguments the first clause has.
    fn factory<'a>(
        &self,
        recv: &'a Expr,
        name: &'a str,
        args: &'a [Expr],
    ) -> Option<(&'a str, &'a str, &'a Expr, &'a Expr, usize)> {
        let (companion, name, first, last, count) = match (recv, name, args) {
            (
                Expr::Method {
                    recv,
                    name,
                    args: first,
                    ..
                },
                "apply",
                [last],
            ) => (&**recv, name.as_str(), first.first()?, last, first.len()),
            (_, _, [first, .., last]) => (recv, name, first, last, args.len() - 1),
            _ => return None,
        };
        let Expr::Var(c) = companion else {
            return None;
        };
        (SEQUENCES.contains(&c.as_str())
            && matches!(name, "fill" | "iterate" | "tabulate")
            && self.is_library_name(c))
        .then_some((c.as_str(), name, first, last, count))
    }

    /// The type of `List.fill(n)(x)`, `List.tabulate(n)(f)` or
    /// `LazyList.iterate(x)(f)`.
    fn factory_shape(&self, recv: &Expr, name: &str, args: &[Expr]) -> Option<String> {
        let (companion, factory, first, last, count) = self.factory(recv, name, args)?;
        let (elem, dimensions) = match factory {
            "fill" => (self.shape(last)?, count),
            "iterate" => (self.shape(first)?, 1),
            _ => {
                let indices = vec!["Int".to_string(); count];
                (self.lambda_shape(last, &indices)?, count)
            }
        };
        Some((0..dimensions).fold(elem, |t, _| format!("{companion}[{t}]")))
    }

    /// The function `f` of `iterate(seed)(f)` with its parameter typed.
    pub(super) fn typed_step(&self, seed: &Expr, f: &Expr) -> Expr {
        let ty = self.shape(seed).map(|t| format!("{t}=>{t}"));
        typed_literal(f, ty.as_deref())
    }

    /// The type of a function literal's body when its parameters are `params`.
    fn lambda_shape(&self, f: &Expr, params: &[String]) -> Option<String> {
        let Expr::Lambda {
            params: names,
            body,
            ..
        } = f
        else {
            let (_, result) =
                function_parts(&self.shape(f)?).map(|(p, r)| (p.len(), r.to_string()))?;
            return Some(result);
        };
        let params = untupled(params, names.len());
        let mark = self.body_params.borrow().len();
        self.push_shapes(
            names
                .iter()
                .enumerate()
                .map(|(i, n)| (n.clone(), params.get(i).cloned()))
                .collect(),
        );
        let shape = self.shape(body);
        self.body_params.borrow_mut().truncate(mark);
        shape
    }

    /// The types of the parameters of a function passed to `recv.name(…)`.
    fn param_shapes(&self, recv: &Expr, name: &str, args: &[Expr]) -> Vec<String> {
        if let Some((_, factory, first, _, count)) = self.factory(recv, name, args) {
            return match factory {
                "iterate" => self.shape(first).into_iter().collect(),
                _ => vec!["Int".to_string(); count],
            };
        }
        let Some(rt) = self.shape(recv) else {
            return Vec::new();
        };
        let Some(elem) = self.element(&rt) else {
            return Vec::new();
        };
        let option = matches!(parts(&rt).0, "Option" | "Some");
        let either = matches!(parts(&rt).0, "Either" | "Try");
        let both = |a: Option<String>, b: Option<String>| match (a, b) {
            (Some(a), Some(b)) => vec![a, b],
            _ => Vec::new(),
        };
        match (name, args) {
            ("foldLeft" | "scanLeft", [seed, _]) => both(self.shape(seed), Some(elem)),
            ("foldRight" | "scanRight", [seed, _]) => both(Some(elem), self.shape(seed)),
            ("fold", [_, _]) if option => vec![elem],
            ("fold", [seed, _]) if !either && self.shape(seed).as_ref() == Some(&elem) => {
                vec![elem.clone(), elem]
            }
            ("reduce" | "reduceLeft" | "reduceRight" | "reduceOption" | "sortWith", _) => {
                vec![elem.clone(), elem]
            }
            ("collect" | "tapEach" | "distinctBy" | "mapInPlace" | "filterInPlace", _) => {
                vec![elem]
            }
            _ if ELEMENT_TRAVERSALS.contains(&name) => vec![elem],
            _ => Vec::new(),
        }
    }

    /// The two functions of `fold` on an `Either` or a `Try`, whose parameters
    /// differ, each with its type attached.
    pub(super) fn fold_branches(
        &self,
        recv: &Expr,
        name: &str,
        args: &[Expr],
    ) -> Option<Vec<Expr>> {
        let ("fold", [f, g]) = (name, args) else {
            return None;
        };
        let ty = self.shape(recv)?;
        let left = match parts(&ty) {
            ("Either", sides) => sides.first()?.to_string(),
            ("Try", _) => "Throwable".to_string(),
            _ => return None,
        };
        let typed = |f: &Expr, param: &str| typed_literal(f, Some(&format!("{param}=>?")));
        Some(vec![typed(f, &left), typed(g, &self.element(&ty)?)])
    }

    /// The widths of the parameters of the function literals among `args`.
    pub(super) fn lambda_widths(&self, recv: &Expr, name: &str, args: &[Expr]) -> Vec<Width> {
        let Some(arity) = args.iter().find_map(|a| match a {
            Expr::Lambda { params, .. } => Some(params.len()),
            _ => None,
        }) else {
            return Vec::new();
        };
        untupled(&self.param_shapes(recv, name, args), arity)
            .into_iter()
            .map(|t| self.shape_width(Some(t)))
            .collect()
    }

    /// The widths of the parameters of a literal of function type `ty`.
    pub(super) fn function_param_widths(&self, ty: &str) -> Vec<Width> {
        let ty = normalize_type(ty);
        function_parts(&ty)
            .map(|(params, _)| params)
            .unwrap_or_default()
            .into_iter()
            .map(|t| self.shape_width(Some(t.to_string())))
            .collect()
    }

    /// Infer the result type of every `def`, and the type of every member
    /// `val`, that declares none. A body may use a later one, so the pass
    /// repeats until it learns nothing more.
    pub(super) fn infer_results(
        &mut self,
        funcs: &[Func],
        classes: &[ClassDecl],
        objects: &[ObjectDecl],
    ) {
        const PASSES: usize = 4;
        for _ in 0..PASSES {
            let before = self.inferred_ret.len();
            for f in funcs {
                self.infer_def(f.name.clone(), f);
            }
            for c in classes {
                self.current_class =
                    Some((c.name.clone(), c.field_names.iter().cloned().collect()));
                self.widths = self.class_field_widths(&c.name);
                self.infer_members(&c.name, &c.methods, &c.body);
                self.current_class = None;
            }
            for o in objects {
                self.current_object = Some(o.name.clone());
                self.infer_members(&o.name, &o.methods, &o.body);
                self.current_object = None;
            }
            self.widths = HashMap::new();
            if self.inferred_ret.len() == before {
                break;
            }
        }
    }

    fn infer_members(&mut self, owner: &str, methods: &[Func], body: &[Stmt]) {
        for s in body {
            if let StmtKind::Local { name, ty, init, .. } = &s.kind {
                if let Some(t) = self.local_shape(ty.as_deref(), init.as_ref()) {
                    let width = self.shape_width(Some(t.clone()));
                    self.widths.entry(name.clone()).or_insert(width);
                    self.inferred_ret.insert(method_sub_name(owner, name), t);
                }
            }
        }
        for m in methods {
            self.infer_def(method_sub_name(owner, &m.name), m);
        }
    }

    fn infer_def(&mut self, key: String, f: &Func) {
        if f.is_abstract || self.func_ret_ty.contains_key(&key) {
            return;
        }
        let params = f
            .params
            .iter()
            .zip(&f.sig)
            .map(|(p, s)| {
                let ty = s.ty.as_deref().map(normalize_type);
                let ty = match s.vararg {
                    true => ty.map(|t| format!("Seq[{}]", t.trim_end_matches('*'))),
                    false => ty,
                };
                (p.clone(), ty)
            })
            .collect();
        self.push_shapes(params);
        let shape = self.block_shape(&f.body);
        self.body_params.borrow_mut().clear();
        if let Some(t) = shape.filter(|t| t != NOTHING) {
            self.inferred_ret.insert(key, t);
        }
    }
}

/// The collection type `ty` seen as the more general one `wanted` names: a
/// `List[Int]` is a `Seq[Int]`.
fn seen_as(ty: &str, wanted: &str) -> String {
    const GENERAL: &[&str] = &["Seq", "IndexedSeq", "Iterable", "IterableOnce"];
    let (general, (head, elems)) = (parts(wanted).0, parts(ty));
    if GENERAL.contains(&general) && SEQUENCES.contains(&head) {
        return format!("{general}[{}]", elems.join(","));
    }
    ty.to_string()
}

/// `args` with the named ones at the positions of the parameters `names`.
/// `None` when a parameter before the last one named is left to its default.
fn in_order<'a>(names: &[String], args: &'a [Expr]) -> Option<Cow<'a, [Expr]>> {
    let named = |a: &Expr| matches!(a, Expr::NamedArg { .. });
    if !args.iter().any(named) {
        return Some(Cow::Borrowed(args));
    }
    let ordered = (0..args.len()).map(|i| match &args[i] {
        a if !named(a) => Some(a.clone()),
        _ => args.iter().find_map(|a| match a {
            Expr::NamedArg { name, value } if names.get(i) == Some(name) => Some((**value).clone()),
            _ => None,
        }),
    });
    ordered.collect::<Option<Vec<_>>>().map(Cow::Owned)
}

/// Whether `ty` mentions one of the type parameters `vars`.
fn is_open(ty: &str, vars: &[String]) -> bool {
    type_words(ty).iter().any(|w| vars.contains(w))
}

/// `ty` with `subst` applied, when that leaves none of `vars` in it.
fn closed(ty: &str, vars: &[String], subst: &[(String, String)]) -> Option<String> {
    let bound = type_words(ty)
        .iter()
        .all(|w| !vars.contains(w) || subst.iter().any(|(v, _)| v == w));
    bound.then(|| normalize_type(&substitute_type(ty, subst)))
}

/// `params` as a literal of `arity` parameters takes them: `(a, b) => …` over
/// pairs names the components.
fn untupled(params: &[String], arity: usize) -> Vec<String> {
    if let ([pair], 2..) = (params, arity) {
        let (head, components) = parts(pair);
        if head.is_empty() && components.len() == arity {
            return components.into_iter().map(str::to_string).collect();
        }
        return Vec::new();
    }
    if params.len() == arity {
        params.to_vec()
    } else {
        Vec::new()
    }
}
