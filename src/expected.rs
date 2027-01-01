//! Expected types.
//!
//! Scala types an expression against the type its position expects: the `1` of
//! `Option[Long](1)` and of `xs.foldLeft[Long](1)(f)` is a `Long`, the `1` of
//! `List[Double](1)` a `Double`, and each branch of an `if` where an `Any` is
//! expected keeps its own box. [`expect`] pushes a type down to the expressions
//! that produce the value and rewrites those, so that nothing later has to
//! remember which type arguments a call was written with.
//!
//! An expression this cannot convert here (`n`, `f(x)`) is wrapped in
//! [`TYPED`], which the compiler converts once it knows the expression's own
//! type and which names the type from then on.

use crate::ast::{Expr, MatchArm, Stmt, StmtKind};
use crate::compiler::{function_parts, normalize_type, parts, type_words};
use crate::parser::{ANY_WIDEN, SPREAD, TYPED};

/// The types whose values differ from what an expression of a narrower type
/// evaluates to, in width, in rendering or in box.
const WIDE: &[&str] = &["Long", "Double", "Float", "Any", "AnyVal", "Matchable"];

/// Whether an expression may have to change to become a `ty`.
pub fn is_wide(ty: &str) -> bool {
    type_words(ty).iter().any(|w| WIDE.contains(&w.as_str()))
}

/// Whether the arithmetic on a `ty`, or on what it holds, has a width of its
/// own: [`is_wide`], or an `Int`.
pub fn is_numeric(ty: &str) -> bool {
    is_wide(ty) || type_words(ty).iter().any(|w| w == "Int")
}

/// `e` as it is typed where a `ty` is expected.
pub fn expect(e: Expr, ty: &str) -> Expr {
    if is_wide(ty) {
        push(e, &normalize_type(ty))
    } else {
        e
    }
}

fn push(e: Expr, ty: &str) -> Expr {
    let boxed = |e: Box<Expr>| Box::new(push(*e, ty));
    match e {
        Expr::If {
            cond,
            then,
            els: Some(els),
        } => Expr::If {
            cond,
            then: boxed(then),
            els: Some(boxed(els)),
        },
        Expr::Block(stmts) => Expr::Block(push_result(stmts, ty)),
        Expr::Match { scrut, arms } => Expr::Match {
            scrut,
            arms: push_arms(arms, ty),
        },
        Expr::Try {
            body,
            catches,
            finalizer,
        } => Expr::Try {
            body: push_result(body, ty),
            catches: push_arms(catches, ty),
            finalizer,
        },
        Expr::NamedArg { name, value } => Expr::NamedArg {
            name,
            value: boxed(value),
        },
        Expr::Lambda {
            params,
            body,
            partial,
        } => {
            let body = match function_parts(ty) {
                Some((_, result)) => Box::new(push(*body, result)),
                None => body,
            };
            Expr::Lambda {
                params,
                body,
                partial,
            }
        }
        Expr::Tuple(xs) => match parts(ty) {
            ("", tys) if tys.len() == xs.len() => {
                Expr::Tuple(xs.into_iter().zip(tys).map(|(x, t)| push(x, t)).collect())
            }
            _ => Expr::Tuple(xs),
        },
        Expr::Collection { ctor, elems, targs } if ctor != SPREAD && targs.is_empty() => {
            let elems = match parts(ty) {
                (_, tys) if !tys.is_empty() => expect_elements(elems, &tys),
                _ => elems,
            };
            Expr::Collection { ctor, elems, targs }
        }
        Expr::Call { name, args, line } if is_wrapper(&name) && args.len() == 1 => {
            let content = match (name.as_str(), parts(ty).1.as_slice()) {
                ("Left", [l, _]) => Some(*l),
                ("Right", [_, r]) => Some(*r),
                ("Left" | "Right" | "Failure", _) => None,
                (_, [t]) => Some(*t),
                _ => None,
            };
            let args = match content {
                Some(t) => args.into_iter().map(|a| push(a, t)).collect(),
                None => args,
            };
            Expr::Call { name, args, line }
        }
        leaf => converted(leaf, ty),
    }
}

/// The library's one-argument factories whose result is typed by what they
/// hold.
pub fn is_wrapper(name: &str) -> bool {
    matches!(
        name,
        "Some" | "Option" | "Success" | "Failure" | "Try" | "Left" | "Right" | "Future"
    )
}

/// The elements of a collection of type arguments `targs`: one for a sequence,
/// a key and a value for a map.
pub fn expect_elements(elems: Vec<Expr>, targs: &[&str]) -> Vec<Expr> {
    let elem = match targs {
        [t] => t.to_string(),
        kv => format!("({})", kv.join(",")),
    };
    elems.into_iter().map(|x| expect(x, &elem)).collect()
}

fn push_result(mut stmts: Vec<Stmt>, ty: &str) -> Vec<Stmt> {
    if let Some(Stmt { kind, line }) = stmts.pop() {
        let kind = match kind {
            StmtKind::Expr(e) => StmtKind::Expr(push(e, ty)),
            StmtKind::If { cond, then, els } if !els.is_empty() => StmtKind::If {
                cond,
                then: push_result(then, ty),
                els: push_result(els, ty),
            },
            other => other,
        };
        stmts.push(Stmt { kind, line });
    }
    stmts
}

fn push_arms(arms: Vec<MatchArm>, ty: &str) -> Vec<MatchArm> {
    arms.into_iter()
        .map(|arm| MatchArm {
            body: push_result(arm.body, ty),
            ..arm
        })
        .collect()
}

/// An expression with no parts of its own to type, as a `ty`.
fn converted(e: Expr, ty: &str) -> Expr {
    let call = |name: &str, args: Vec<Expr>| Expr::Call {
        name: name.to_string(),
        args,
        line: 0,
    };
    match (ty, e) {
        (_, e @ (Expr::Throw { .. } | Expr::Null | Expr::Str(_) | Expr::Bool(_))) => e,
        (_, e @ Expr::Collection { .. }) => e,
        ("Long", Expr::Int(n)) => Expr::Long(n),
        ("Long", Expr::Char(c)) => Expr::Long(i64::from(u32::from(c))),
        ("Double", Expr::Int(n) | Expr::Long(n)) => Expr::Float(n as f64),
        ("Float", Expr::Int(n) | Expr::Long(n)) => Expr::Float32(f64::from(n as f32)),
        // The function boundary of a placeholder lies outside it.
        ("Long" | "Double" | "Float", e @ Expr::Placeholder) => Expr::Method {
            recv: Box::new(e),
            name: format!("to{ty}"),
            args: Vec::new(),
            line: 0,
        },
        ("Long" | "Double" | "Float", e) => call(TYPED, vec![e, Expr::Str(ty.to_string())]),
        ("Any" | "AnyVal" | "Matchable", e) => call(ANY_WIDEN, vec![e]),
        (_, e) => e,
    }
}

/// The arguments of the library member `name` called with the type arguments
/// `targs`, each as the type its parameter has. A member this does not know
/// keeps its arguments as they are written.
pub fn library_args(name: &str, targs: &[String], mut args: Vec<Expr>) -> Vec<Expr> {
    let joined = targs.join(",");
    let of = match targs {
        [one] => one.clone(),
        _ => format!("({joined})"),
    };
    let to = |t: &str| format!("?=>{t}");
    let one = targs.len() == 1;
    let types = match (name, args.len()) {
        ("map" | "collect" | "mapValues", 1) => vec![to(&of)],
        ("flatMap", 1) => vec![to(&match targs {
            [t] => format!("IterableOnce[{t}]"),
            _ => format!("Either[{joined}]"),
        })],
        ("foldLeft" | "foldRight" | "scanLeft" | "scanRight", 2) if one => {
            vec![of.clone(), to(&of)]
        }
        ("fold", 2) if one => match args[0] {
            Expr::Lambda { .. } => vec![to(&of), to(&of)],
            _ => vec![of.clone(), to(&of)],
        },
        ("reduce" | "reduceLeft" | "reduceRight" | "reduceOption", 1) if one => vec![to(&of)],
        ("sortBy" | "maxBy" | "minBy" | "groupBy" | "distinctBy", 1) if one => vec![to(&of)],
        ("groupMap", 2) => targs.iter().map(|t| to(t)).collect(),
        ("groupMapReduce", 3) => targs.iter().chain(targs.last()).map(|t| to(t)).collect(),
        (
            "getOrElse" | "contains" | "indexOf" | ":+" | "+:" | "appended" | "prepended"
            | "successful" | "continually" | "apply",
            1,
        ) if one => vec![of],
        ("orElse", 1) if one => vec![format!("Option[{of}]")],
        ("updated", 2) if one => vec!["Int".to_string(), of],
        ("range", _) if one => vec![of; args.len()],
        ("fill" | "when" | "unless", 2..) if one => {
            let mut types = vec!["Int".to_string(); args.len() - 1];
            types.push(of);
            types
        }
        ("tabulate", 2..) if one => {
            let mut types = vec!["Int".to_string(); args.len() - 1];
            types.push(to(&of));
            types
        }
        ("iterate", 2) if one => vec![of.clone(), to(&of)],
        ("iterate", 3) if one => vec![of.clone(), "Int".to_string(), to(&of)],
        _ => return args,
    };
    for (arg, ty) in args.iter_mut().zip(&types) {
        let e = std::mem::replace(arg, Expr::Null);
        // A function that is not written out has its own type already.
        *arg = match e {
            Expr::Lambda { .. } => expect(e, ty),
            e if ty.contains("=>") => e,
            e => expect(e, ty),
        };
    }
    args
}
