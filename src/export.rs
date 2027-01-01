//! `export path.{a, b as c, *}` in a class or object body: a forwarding `def`
//! per exported member, as scalac generates them.
//!
//! The clauses are collected while parsing and expanded once every type of the
//! unit is known, since the exported type may be declared below the clause.

use crate::ast::{ClassDecl, Expr, Func, ObjectDecl, ParamSig, Stmt, StmtKind};
use crate::parser::SPREAD;

/// The longest argument list a library member is forwarded with: its signature
/// is not known here, so there is one forwarder per argument count.
const LIBRARY_ARITY: usize = 3;

/// One `export` clause of the type `owner`.
pub(crate) struct Export {
    pub owner: String,
    pub in_object: bool,
    /// `a.b` of `export a.b.{…}`.
    pub path: Vec<String>,
    pub selectors: Vec<Selector>,
    pub line: u32,
}

pub(crate) enum Selector {
    /// `name`, or `name as alias`; an alias of `_` withholds the member from a
    /// wildcard in the same clause.
    Named(String, String),
    Wildcard,
}

/// What a path segment denotes.
enum Source {
    Class(String),
    Object(String),
    Library,
}

/// A member a clause may forward to.
struct Member {
    name: String,
    /// `None` for a field.
    def: Option<Func>,
}

/// Add the forwarders of `exports`, in source order, to their owners.
pub(crate) fn expand(
    exports: Vec<Export>,
    classes: &mut [ClassDecl],
    objects: &mut [ObjectDecl],
) -> Result<(), String> {
    for export in exports {
        let forwarders = Types { classes, objects }.forwarders(&export)?;
        if export.in_object {
            if let Some(o) = objects.iter_mut().find(|o| o.name == export.owner) {
                o.methods.extend(forwarders);
            }
        } else if let Some(c) = classes.iter_mut().find(|c| c.name == export.owner) {
            c.methods.extend(forwarders);
        }
    }
    Ok(())
}

struct Types<'a> {
    classes: &'a [ClassDecl],
    objects: &'a [ObjectDecl],
}

impl Types<'_> {
    fn forwarders(&self, export: &Export) -> Result<Vec<Func>, String> {
        let owner = if export.in_object {
            Source::Object(export.owner.clone())
        } else {
            Source::Class(export.owner.clone())
        };
        let (source, path) = self.resolve(&owner, export)?;
        let members = self.members(&source);
        let own = self.members(&owner);
        let mut out = Vec::new();
        for selector in &export.selectors {
            match selector {
                Selector::Named(_, alias) if alias == "_" => {}
                Selector::Named(name, alias) => {
                    let mut found = members.iter().filter(|m| m.name == *name).peekable();
                    if found.peek().is_some() {
                        out.extend(found.map(|m| forwarder(&path, m, alias, export.line)));
                    } else if matches!(source, Source::Library) {
                        out.extend(library_forwarders(&path, name, alias, export.line));
                    } else {
                        return Err(format!(
                            "scalars: no eligible member {name} at {} (line {})",
                            export.path.join("."),
                            export.line
                        ));
                    }
                }
                Selector::Wildcard => {
                    if matches!(source, Source::Library) {
                        return Err(format!(
                            "scalars: `export {}.*` of a library type is not modelled; name the members (line {})",
                            export.path.join("."),
                            export.line
                        ));
                    }
                    let named = |m: &Member| {
                        export
                            .selectors
                            .iter()
                            .any(|s| matches!(s, Selector::Named(n, _) if *n == m.name))
                    };
                    out.extend(
                        members
                            .iter()
                            .filter(|m| !named(m) && own.iter().all(|o| o.name != m.name))
                            .map(|m| forwarder(&path, m, &m.name, export.line)),
                    );
                }
            }
        }
        Ok(out)
    }

    /// What an export's path denotes, and the expression that reads it inside
    /// the owner.
    fn resolve(&self, owner: &Source, export: &Export) -> Result<(Source, Expr), String> {
        let (head, rest) = export
            .path
            .split_first()
            .ok_or_else(|| format!("scalars: `export` needs a path (line {})", export.line))?;
        let (mut at, mut read) = if let Some(s) = self.field_type(owner, head) {
            let this = Expr::Var("this".to_string());
            (s, select(this, head, Vec::new(), export.line))
        } else if self.objects.iter().any(|o| o.name == *head) {
            (Source::Object(head.clone()), Expr::Var(head.clone()))
        } else {
            return Err(format!("scalars: not found: {head} (line {})", export.line));
        };
        for segment in rest {
            if self.objects.iter().any(|o| o.name == *segment) {
                at = Source::Object(segment.clone());
                read = Expr::Var(segment.clone());
                continue;
            }
            at = self.field_type(&at, segment).ok_or_else(|| {
                format!(
                    "scalars: value {segment} is not a member of {} (line {})",
                    export.path.join("."),
                    export.line
                )
            })?;
            read = select(read, segment, Vec::new(), export.line);
        }
        Ok((at, read))
    }

    /// The type of the field or constructor parameter `name` of `source`.
    fn field_type(&self, source: &Source, name: &str) -> Option<Source> {
        let (body, parents) = match source {
            Source::Class(c) => {
                let c = self.classes.iter().find(|d| d.name == *c)?;
                if let Some(i) = c.params.iter().position(|p| p == name) {
                    return Some(self.named_type(c.param_tys[i].as_deref()?));
                }
                (&c.body, &c.parents)
            }
            Source::Object(o) => {
                let o = self.objects.iter().find(|d| d.name == *o)?;
                (&o.body, &o.parents)
            }
            Source::Library => return None,
        };
        let declared = body.iter().find_map(|s| match &s.kind {
            StmtKind::Local {
                name: n, ty, init, ..
            } if n == name => Some(match (ty, init) {
                (Some(ty), _) => self.named_type(ty),
                (None, Some(Expr::New { name, .. } | Expr::Call { name, .. })) => {
                    self.named_type(name)
                }
                _ => Source::Library,
            }),
            _ => None,
        });
        declared.or_else(|| {
            parents
                .iter()
                .find_map(|p| self.field_type(&Source::Class(p.clone()), name))
        })
    }

    fn named_type(&self, ty: &str) -> Source {
        let base = ty.split('[').next().unwrap_or(ty);
        let base = base.rsplit('.').next().unwrap_or(base).trim();
        if self.classes.iter().any(|c| c.name == base) {
            Source::Class(base.to_string())
        } else if ty.ends_with(".type") {
            let object = ty.trim_end_matches(".type");
            Source::Object(object.rsplit('.').next().unwrap_or(object).to_string())
        } else {
            Source::Library
        }
    }

    /// The members of `source`, its own before the inherited ones they override.
    fn members(&self, source: &Source) -> Vec<Member> {
        let (methods, fields, parents, generic) = match source {
            Source::Class(name) => match self.classes.iter().find(|c| c.name == *name) {
                Some(c) => (&c.methods, c.field_names.clone(), &c.parents, true),
                None => return Vec::new(),
            },
            Source::Object(name) => match self.objects.iter().find(|o| o.name == *name) {
                Some(o) => {
                    let fields = o.body.iter().filter_map(|s| match &s.kind {
                        StmtKind::Local { name, .. } => Some(name.clone()),
                        _ => None,
                    });
                    (&o.methods, fields.collect(), &o.parents, false)
                }
                None => return Vec::new(),
            },
            Source::Library => return Vec::new(),
        };
        let mut out: Vec<Member> = methods
            .iter()
            .map(|f| Member {
                name: f.name.clone(),
                def: Some(Func {
                    // A class's result may name its type parameters, which mean
                    // nothing in the exporting type.
                    ret_ty: f.ret_ty.clone().filter(|_| !generic || is_primitive(f)),
                    ..f.clone()
                }),
            })
            .chain(fields.into_iter().map(|name| Member { name, def: None }))
            // Generated members: overload variants, lazy cells.
            .filter(|m| !m.name.contains('$'))
            .collect();
        for parent in parents {
            for m in self.members(&Source::Class(parent.clone())) {
                let arity = |m: &Member| m.def.as_ref().map_or(0, |f| f.params.len());
                if !out
                    .iter()
                    .any(|o| o.name == m.name && arity(o) == arity(&m))
                {
                    out.push(m);
                }
            }
        }
        out
    }
}

fn is_primitive(f: &Func) -> bool {
    matches!(
        f.ret_ty.as_deref(),
        Some("Int" | "Long" | "Double" | "Float" | "Boolean" | "Char" | "String" | "Unit")
    )
}

fn select(recv: Expr, name: &str, args: Vec<Expr>, line: u32) -> Expr {
    Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args,
        line,
    }
}

fn forwarder(path: &Expr, member: &Member, alias: &str, line: u32) -> Func {
    let (params, sig, type_params, ret_ty) = match &member.def {
        Some(f) => (
            f.params.clone(),
            f.sig.clone(),
            f.type_params.clone(),
            f.ret_ty.clone(),
        ),
        None => Default::default(),
    };
    let args = params
        .iter()
        .zip(&sig)
        .map(|(p, s)| match s.vararg {
            true => Expr::Collection {
                targs: Vec::new(),
                ctor: SPREAD.to_string(),
                elems: vec![Expr::Var(p.clone())],
            },
            false => Expr::Var(p.clone()),
        })
        .collect();
    Func {
        name: alias.to_string(),
        params,
        sig,
        type_params,
        ret_ty,
        captured: 0,
        body: vec![Stmt {
            line,
            kind: StmtKind::Expr(select(path.clone(), &member.name, args, line)),
        }],
        is_abstract: false,
    }
}

fn library_forwarders<'a>(
    path: &'a Expr,
    name: &'a str,
    alias: &'a str,
    line: u32,
) -> impl Iterator<Item = Func> + 'a {
    (0..=LIBRARY_ARITY).map(move |arity| {
        let params: Vec<String> = (0..arity).map(|i| format!("x${i}")).collect();
        let args = params.iter().cloned().map(Expr::Var).collect();
        Func {
            name: alias.to_string(),
            sig: vec![ParamSig::default(); arity],
            params,
            type_params: Vec::new(),
            ret_ty: None,
            captured: 0,
            body: vec![Stmt {
                line,
                kind: StmtKind::Expr(select(path.clone(), name, args, line)),
            }],
            is_abstract: false,
        }
    })
}
