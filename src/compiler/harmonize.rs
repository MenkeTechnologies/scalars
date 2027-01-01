//! Scala 3's harmonization of numeric literals.
//!
//! Where no type is expected, the branches of an `if`, the arms of a `match` or
//! a `try` and the arguments of a repeated parameter are brought to one numeric
//! type: when all are numeric and every one but the `Int` constants has the
//! same type, the constants are converted to it. `List(1, 2.5)` is
//! `List(1.0, 2.5)` and `if (c) 1 else 2.0` a `Double`; `List(n, 2.5)` keeps
//! its `Int` `n`, and nothing changes where an `Any` is expected.

use super::*;

/// The value of an `Int` constant expression.
fn int_constant(e: &Expr) -> Option<i32> {
    match e {
        Expr::Int(n) => i32::try_from(*n).ok(),
        Expr::Unary { op: UnOp::Neg, rhs } => int_constant(rhs).map(i32::wrapping_neg),
        Expr::Binary { op, lhs, rhs } => {
            let (l, r) = (int_constant(lhs)?, int_constant(rhs)?);
            match op {
                BinOp::Add => Some(l.wrapping_add(r)),
                BinOp::Sub => Some(l.wrapping_sub(r)),
                BinOp::Mul => Some(l.wrapping_mul(r)),
                BinOp::Div => l.checked_div(r),
                BinOp::Mod => l.checked_rem(r),
                _ => None,
            }
        }
        Expr::Block(stmts) => match stmts.as_slice() {
            [Stmt {
                kind: StmtKind::Expr(e),
                ..
            }] => int_constant(e),
            _ => None,
        },
        _ => None,
    }
}

/// The `Int` constant `n` as a `ty`, where that loses nothing.
fn constant_as(n: i32, ty: &str) -> Option<Expr> {
    match ty {
        "Char" => u16::try_from(n)
            .ok()
            .and_then(|c| char::from_u32(u32::from(c)))
            .map(Expr::Char),
        "Float" if (n as f32) as i32 != n => None,
        _ => Some(expect(Expr::Int(i64::from(n)), ty)),
    }
}

/// The type expressions of the types `types` are harmonized to.
pub(super) fn harmonic_type<'a>(
    exprs: impl Iterator<Item = (&'a Expr, Option<String>)>,
) -> Option<String> {
    let (mut target, mut constant) = (None, false);
    for (e, ty) in exprs {
        if int_constant(e).is_some() {
            constant = true;
            continue;
        }
        let ty = ty?;
        if !crate::parser::NUMERIC.contains(&ty.as_str())
            || target.as_ref().is_some_and(|t| *t != ty)
        {
            return None;
        }
        target = Some(ty);
    }
    target.filter(|t| constant && t != "Int")
}

impl Compiler {
    /// `e`, which no expected type reaches, with the results of its branches
    /// harmonized. `None` when nothing changes.
    pub(super) fn harmonized(&self, e: &Expr) -> Option<Expr> {
        match e {
            Expr::If {
                cond,
                then,
                els: Some(els),
            } => {
                let mut branches = self.harmonize_branches(&[then, els], |_| {})?.into_iter();
                let mut next = || branches.next().map(Box::new);
                Some(Expr::If {
                    cond: cond.clone(),
                    then: next()?,
                    els: next(),
                })
            }
            Expr::Match { scrut, arms } => {
                let arms = self
                    .harmonize_arms(None, arms, self.shape(scrut).as_deref())?
                    .1;
                Some(Expr::Match {
                    scrut: scrut.clone(),
                    arms,
                })
            }
            Expr::Try {
                body,
                catches,
                finalizer,
            } => {
                let (body, catches) = self.harmonize_arms(Some(body), catches, None)?;
                Some(Expr::Try {
                    body,
                    catches,
                    finalizer: finalizer.clone(),
                })
            }
            Expr::Block(stmts) => self.harmonized_block(stmts).map(Expr::Block),
            _ => None,
        }
    }

    /// [`Self::harmonized`] for a block, whose last statement is its result.
    pub(super) fn harmonized_block(&self, stmts: &[Stmt]) -> Option<Vec<Stmt>> {
        let (last, init) = stmts.split_last()?;
        let branches = match &last.kind {
            StmtKind::Expr(
                Expr::If { els: Some(_), .. }
                | Expr::Match { .. }
                | Expr::Try { .. }
                | Expr::Block(_),
            ) => true,
            StmtKind::If { els, .. } => !els.is_empty(),
            _ => false,
        };
        if !branches {
            return None;
        }
        let mark = self.body_params.borrow().len();
        self.push_locals(init);
        let kind = match &last.kind {
            StmtKind::If { cond, then, els } => self
                .harmonized(&Expr::If {
                    cond: Box::new(cond.clone()),
                    then: Box::new(Expr::Block(then.clone())),
                    els: Some(Box::new(Expr::Block(els.clone()))),
                })
                .map(StmtKind::Expr),
            StmtKind::Expr(e) => self.harmonized(e).map(StmtKind::Expr),
            _ => None,
        };
        self.body_params.borrow_mut().truncate(mark);
        let mut out = init.to_vec();
        out.push(Stmt {
            line: last.line,
            kind: kind?,
        });
        Some(out)
    }

    /// `branches` brought to one numeric type, each first harmonized itself and
    /// read in the scope `enter` opens for it. `None` when none changes.
    fn harmonize_branches(&self, branches: &[&Expr], enter: impl Fn(usize)) -> Option<Vec<Expr>> {
        let mut changed = false;
        let typed: Vec<(Expr, Option<String>)> = branches
            .iter()
            .enumerate()
            .map(|(i, b)| {
                let mark = self.body_params.borrow().len();
                enter(i);
                let inner = self.harmonized(b);
                changed |= inner.is_some();
                let e = inner.unwrap_or_else(|| (*b).clone());
                let shape = self.shape(&e);
                self.body_params.borrow_mut().truncate(mark);
                (e, shape)
            })
            .collect();
        let target = harmonic_type(typed.iter().map(|(e, t)| (e, t.clone())));
        if !changed && target.is_none() {
            return None;
        }
        let branch = |(e, _): (Expr, _)| match &target {
            Some(t) => int_constant(&e)
                .and_then(|n| constant_as(n, t))
                .unwrap_or(e),
            None => e,
        };
        Some(typed.into_iter().map(branch).collect())
    }

    /// The bodies of a `match`'s arms, or of a `try` and its `catch`es, brought
    /// to one numeric type.
    fn harmonize_arms(
        &self,
        body: Option<&Vec<Stmt>>,
        arms: &[MatchArm],
        scrut: Option<&str>,
    ) -> Option<(Vec<Stmt>, Vec<MatchArm>)> {
        let first = usize::from(body.is_some());
        let blocks = body.into_iter().chain(arms.iter().map(|a| &a.body));
        let blocks: Vec<Expr> = blocks.map(|b| Expr::Block(b.clone())).collect();
        let harmonized = self.harmonize_branches(&blocks.iter().collect::<Vec<_>>(), |i| {
            if let Some(arm) = i.checked_sub(first).map(|i| &arms[i]) {
                self.push_shapes(self.binder_shapes(&arm.pat, scrut));
            }
        })?;
        let mut bodies = harmonized.into_iter().map(|e| match e {
            Expr::Block(stmts) => stmts,
            e => vec![Stmt {
                line: 0,
                kind: StmtKind::Expr(e),
            }],
        });
        let body = match body {
            Some(_) => bodies.next()?,
            None => Vec::new(),
        };
        let arms = arms.iter().zip(bodies).map(|(arm, body)| MatchArm {
            body,
            ..arm.clone()
        });
        Some((body, arms.collect()))
    }

    /// The elements of a collection literal written without type arguments, or
    /// the arguments of a generic repeated parameter, harmonized.
    pub(super) fn harmonized_elements(&self, elems: &[Expr]) -> Option<Vec<Expr>> {
        // Nothing to convert, found without typing anything.
        let branches = |e: &Expr| matches!(e, Expr::If { .. } | Expr::Match { .. });
        if !elems
            .iter()
            .any(|e| int_constant(e).is_some() || branches(e))
            || elems.iter().all(|e| matches!(e, Expr::Int(_)))
        {
            return None;
        }
        let harmonized = self.harmonize_branches(&elems.iter().collect::<Vec<_>>(), |_| {});
        let elems = harmonized.as_deref().unwrap_or(elems);
        // Elements still of several types have none in common but `AnyVal` or
        // `Any`, where an integer keeps its own box.
        let widths: HashSet<Option<String>> = elems.iter().map(|e| self.shape(e)).collect();
        if widths.len() > 1 && widths.contains(&Some("Long".to_string())) {
            let boxed = elems.iter().map(|e| self.widened(e, "Any"));
            return Some(
                boxed
                    .zip(elems)
                    .map(|(w, e)| w.unwrap_or_else(|| e.clone()))
                    .collect(),
            );
        }
        harmonized
    }

    /// Evaluate `e` where no type is expected of it.
    pub(super) fn open_expr(&mut self, e: &Expr) -> Result<(), String> {
        match self.harmonized(e) {
            Some(h) => self.expr(&h),
            None => self.expr(e),
        }
    }
}
