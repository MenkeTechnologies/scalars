//! A recursive-descent parser with precedence-climbing for expressions.
//!
//! Grammar: a compilation unit is an entry `object Name { ... }`, optionally
//! alongside top-level `class`/`case class`/`object`/`trait` declarations. scalars
//! locates the entry point two ways: an `object Name extends App { <body> }`
//! runs `<body>` directly, and an `object Name { ... def main(args: …) = { <body> }
//! ... }` runs its `main`. Other members are skipped so an object that also
//! declares helpers still finds its entry point. Statements cover `val`/`var`
//! bindings, assignments, `if`/`while`, the Scala range `for`, `println`/`print`,
//! and bare expressions. Statements are separated by inferred line breaks or
//! explicit `;` (see the lexer).

use crate::ast::*;
use crate::compiler::type_words;
use crate::expected::{expect, expect_elements, is_numeric, is_wrapper, library_args};
use crate::export::{Export, Selector};
use crate::lexer::{Tok, Token, CONTEXT_ARROW};
use std::collections::{HashMap, HashSet};

/// The names of the numeric types.
pub(crate) const NUMERIC: [&str; 7] = ["Int", "Long", "Float", "Double", "Char", "Short", "Byte"];

/// The synthetic call `new Array[T](n)` desugars to; lowered by
/// [`crate::compiler`] to the zero-filling array builtin.
pub const NEW_ARRAY: &str = "$new_array";
/// The desugar target of `new java.util.ArrayList[T](…)` and the other
/// [`JAVA_UTIL_CLASSES`]: the class's simple name, then the arguments.
pub const JAVA_NEW: &str = "$java_new";
/// `Using`'s `preferentiallySuppress(primary, secondary)`: the one of the two
/// exceptions that wins — `secondary` only when it ranks above `primary`
/// (`VirtualMachineError` > `LinkageError` > `InterruptedException` > a
/// non-fatal one > a `ControlThrowable`) — with the
/// other added to its suppressed list.
pub const USING_SUPPRESS: &str = "$using_suppress";
/// A fresh `Using.Manager`: `use(r)`/`use.acquire(r)` register `r`.
pub const USING_MANAGER: &str = "$using_manager";
/// Close a `Using.Manager`: no more resources may be registered, and the
/// answer is a `List` of those registered, the last first.
pub const USING_RELEASE: &str = "$using_release";
/// The desugar target of `TreeSet(…)(using ord)`: the collection, then the
/// ordering it is held under.
pub const WITH_ORDERING: &str = "$with_ordering";
/// The member that makes an `Int` range the `NumericRange[Int]` an
/// `IterableFactory.range` builds (`Seq.range(1, 4)`); a `Long`, `BigInt` or
/// `Char` range already is one.
pub const NUMERIC_RANGE: &str = "$numeric_range";
/// The `java.util` classes `new` builds as the JDK's own.
pub const JAVA_UTIL_CLASSES: &[&str] = &[
    "Locale",
    "ArrayList",
    "LinkedList",
    "HashMap",
    "HashSet",
    "ArrayDeque",
    "TreeMap",
    "TreeSet",
    "PriorityQueue",
];

/// The function an auxiliary constructor `def this(…)` of `class` with `arity`
/// parameters lowers to (see `Parser::auxiliary_ctor`).
pub fn aux_ctor_name(class: &str, arity: usize) -> String {
    format!("{class}$this${arity}")
}

/// The reserved collection constructor that marks a varargs SPREAD argument
/// (`f(xs: _*)`). It holds the one spread operand. `Compiler::adapt_args`
/// strips it at a call site whose parameter is repeated; anywhere else it
/// reaches `Compiler::collection`, which rejects it by name.
pub const SPREAD: &str = "$spread";

/// The name prefix of an `s"…"` interpolated PATTERN (`case s"a$x" =>`): the
/// literal parts follow it, joined by U+0001, so the pattern travels as an
/// ordinary value-position extractor and `Compiler` lowers it to the glob
/// `StringContext.s.unapplySeq` performs. The name is reserved: an extractor
/// a program itself names `$sglob$…` is not supported.
pub const SGLOB_PATTERN: &str = "$sglob$";
/// The name a custom interpolator pattern `case id"…"` carries: this prefix,
/// the interpolator's name and the RAW literal parts, `\u{1}`-separated. The
/// extractor is `StringContext(parts…).id`.
pub const SCPAT_PATTERN: &str = "$scpat$";

/// The collection-constructor name of `scala.collection.immutable.Queue`, which
/// a bare `Queue` (the mutable one) cannot spell.
pub const IMMUTABLE_QUEUE: &str = "immutable.Queue";
/// The throwable a `scala.util.boundary` `break` raises — `scala.util.boundary$Break`,
/// a `RuntimeException`. Spelled with the `$` so no program name can collide.
pub const BOUNDARY_BREAK: &str = "boundary$Break";
/// The internal call answering the `Label` a `break` leaves through: the
/// innermost given one the value fits. Its argument is that value, when it is a
/// literal or a name.
pub const BOUNDARY_LABEL: &str = " boundary$label";

/// Parse Scala `src` into a [`Program`].
pub fn parse(src: &str) -> Result<Program, String> {
    let mut p = Parser::new(crate::lexer::lex(src)?);
    let mut prog = p.program()?;
    // Block-local `def`s are still statements at this point; scope, uniquely
    // rename, and lambda-lift them into the flat namespace the compiler wants.
    // Types nested in a definition are closed over it first, so what they
    // capture is renamed and threaded like any other read.
    crate::scoping::close_types(&mut prog)?;
    crate::resolve::resolve(&mut prog)?;
    Ok(prog)
}

struct Parser {
    toks: Vec<Token>,
    pos: usize,
    /// User-defined `def`s collected while parsing (both object members and
    /// `def`s hoisted out of a body block). Flattened into `Program::functions`.
    funcs: Vec<Func>,
    /// Top-level `class`/`case class` declarations.
    classes: Vec<ClassDecl>,
    /// Top-level non-entry `object`/`case object` declarations.
    objects: Vec<ObjectDecl>,
    /// What each `import`'s named selectors bind — see [`Program::imports`].
    imports: HashMap<String, Vec<String>>,
    /// The type of the function literal read last, when every parameter of it
    /// is annotated.
    literal_type: Option<String>,
    /// The `export` clauses of class and object bodies.
    exports: Vec<Export>,
    /// How many `scala.util.boundary` blocks were read, which numbers their labels.
    boundary_seq: usize,
    /// The package paths a WILDCARD `import` opened — see
    /// [`Program::import_wildcards`].
    wildcards: Vec<Vec<String>>,
    /// `implicit val NAME: TY` declarations — see [`Program::implicits`].
    implicits: Vec<(String, String)>,
    /// The givens the statement just parsed declared, for [`Self::block`].
    fresh_givens: Vec<(String, String)>,
    /// See [`Program::block_givens`].
    block_givens: HashSet<String>,
    /// `extension` declarations — see [`Program::extensions`].
    extensions: Vec<(String, String, String)>,
    /// See [`Program::member_extensions`].
    member_extensions: Vec<MemberExtension>,
    /// See [`Program::class_tparams`].
    class_tparams: HashMap<String, Vec<String>>,
    /// See [`Program::implicit_classes`].
    implicit_classes: Vec<String>,
    /// See [`Program::cond_givens`].
    cond_givens: Vec<CondGiven>,
    /// See [`Program::ctor_implicits`].
    ctor_implicits: HashMap<String, CtorImplicits>,
    /// Whether the expression about to be parsed is the operand of an
    /// assignment operator, which a second one after it does not belong to.
    assigned_operand: bool,
    /// Implicit conversions — see [`Program::conversions`].
    conversions: Vec<Conversion>,
    /// The enclosing `object`/`class` names while a body is parsed.
    type_path: Vec<String>,
    /// See [`Program::jvm_prefixes`].
    jvm_prefixes: HashMap<String, String>,
    /// How many anonymous `given`s have been named so far. A `given` need not
    /// be named by the program (`given Int = 5`), but it still has to be a
    /// binding for a call site to reference, so one is synthesized.
    givens: usize,
    /// How many anonymous classes (`new T { … }`, `new C with M`) have been
    /// synthesized so far; each is declared under a fresh `$anon` name.
    anon_classes: usize,
    /// Monotonic id for the resource binders `scala.util.Using` desugars to.
    usings: usize,
    /// Every `enum` in the unit, mapped to its case names in declaration
    /// order — collected by [`scan_enums`] before parsing starts, so a
    /// qualified `Color.Red` resolves even where it is written above the `enum`.
    enums: HashMap<String, Vec<String>>,
    /// `type Name = Ty` aliases in scope, name to the (already expanded) type
    /// text. Types are plain strings here, and every consumer matches on the
    /// written name (`Double`, `List[Int]`), so an alias has to be substituted
    /// where it is read — otherwise `val x: Num = 3` with `type Num = Double`
    /// loses the `Double` and prints `3`.
    type_aliases: HashMap<String, (Vec<String>, String)>,
    /// The `def`s declared with an EMPTY first parameter clause and more after
    /// it (`def m()(x: Int)`) — collected by [`scan_empty_first_clause`]. Only
    /// for these does `o.m()(5)` supply one call's two clauses; for any other
    /// method an empty clause ends the call and `(5)` applies its result.
    empty_first_clause: HashSet<String>,
    /// See [`scan_def_clauses`].
    def_clauses: HashMap<String, HashSet<usize>>,
    /// The types declared since the innermost enclosing body opened, awaiting
    /// the body that owns them (see [`Program::member_types`]).
    declared: Vec<String>,
    /// The symbolic names the program declares as methods.
    user_operators: HashSet<String>,
    /// See [`scan_instance_defs`].
    instance_defs: HashSet<String>,
    /// See [`scan_numeric_aliases`].
    numeric_aliases: HashMap<String, String>,
    /// The names the program declares as classes, traits, enums or objects.
    declared_types: HashSet<String>,
    /// See the same-named fields of [`Program`].
    member_types: HashMap<String, Vec<String>>,
    local_types: HashSet<String>,
    self_aliases: HashMap<String, String>,
    self_types: HashMap<String, Vec<String>>,
    parent_types: HashMap<String, Vec<String>>,
    func_owners: HashMap<String, Vec<String>>,
}

impl Parser {
    fn new(toks: Vec<Token>) -> Self {
        let enums = scan_enums(&toks);
        let empty_first_clause = scan_empty_first_clause(&toks);
        let def_clauses = scan_def_clauses(&toks);
        let user_operators = scan_user_operators(&toks);
        let instance_defs = scan_instance_defs(&toks);
        let numeric_aliases = scan_numeric_aliases(&toks);
        let declared_types = scan_declared_types(&toks);
        Parser {
            toks,
            pos: 0,
            funcs: Vec::new(),
            classes: Vec::new(),
            objects: Vec::new(),
            imports: HashMap::new(),
            literal_type: None,
            exports: Vec::new(),
            boundary_seq: 0,
            wildcards: Vec::new(),
            implicits: Vec::new(),
            fresh_givens: Vec::new(),
            block_givens: HashSet::new(),
            extensions: Vec::new(),
            member_extensions: Vec::new(),
            class_tparams: HashMap::new(),
            implicit_classes: Vec::new(),
            cond_givens: Vec::new(),
            ctor_implicits: HashMap::new(),
            assigned_operand: false,
            conversions: Vec::new(),
            type_path: Vec::new(),
            jvm_prefixes: HashMap::new(),
            givens: 0,
            anon_classes: 0,
            usings: 0,
            enums,
            type_aliases: HashMap::new(),
            empty_first_clause,
            def_clauses,
            instance_defs,
            numeric_aliases,
            declared_types,
            user_operators,
            declared: Vec::new(),
            member_types: HashMap::new(),
            local_types: HashSet::new(),
            self_aliases: HashMap::new(),
            self_types: HashMap::new(),
            parent_types: HashMap::new(),
            func_owners: HashMap::new(),
        }
    }
}

/// See [`Parser::user_operators`].
fn scan_user_operators(toks: &[Token]) -> HashSet<String> {
    toks.windows(2)
        .filter(|w| w[0].kind == Tok::Def)
        .filter_map(|w| def_operator(&w[1].kind))
        .collect()
}

/// The transparent aliases of a numeric type (`type Id = Long`), by name: what
/// a use ahead of the declaration or through its owner (`Types.Id`) stands for.
/// A name given two meanings, or that of a type parameter, is left out.
fn scan_numeric_aliases(toks: &[Token]) -> HashMap<String, String> {
    let kind = |i: usize| toks.get(i).map(|t| &t.kind);
    let word = |i: usize| match kind(i) {
        Some(Tok::Ident(w)) => w.as_str(),
        _ => "",
    };
    let mut found: HashMap<String, Option<String>> = HashMap::new();
    for i in 0..toks.len() {
        let name = word(i + 1);
        if word(i) == "type" && !name.is_empty() {
            let full = word(i + 3);
            let ends = !matches!(kind(i + 4), Some(Tok::Dot | Tok::LBracket | Tok::Op(_)))
                && !kind(i + 4).is_some_and(Tok::is_arrow);
            let transparent = i == 0 || word(i - 1) != "opaque";
            let numeric = matches!(full, "Int" | "Long" | "Double" | "Float");
            let meaning = (kind(i + 2) == Some(&Tok::Assign) && ends && transparent && numeric)
                .then(|| full.to_string());
            found
                .entry(name.to_string())
                .and_modify(|m| {
                    if *m != meaning {
                        *m = None;
                    }
                })
                .or_insert(meaning);
        }
        let declares = kind(i) == Some(&Tok::Def) || matches!(word(i), "class" | "trait" | "enum");
        if declares && kind(i + 2) == Some(&Tok::LBracket) {
            for t in toks[i + 3..].iter().take_while(|t| t.kind != Tok::RBracket) {
                if let Tok::Ident(w) = &t.kind {
                    found.insert(w.clone(), None);
                }
            }
        }
    }
    found
        .into_iter()
        .filter_map(|(name, full)| Some((name, full?)))
        .collect()
}

/// See [`Parser::declared_types`].
fn scan_declared_types(toks: &[Token]) -> HashSet<String> {
    toks.windows(2)
        .filter_map(|w| match (&w[0].kind, &w[1].kind) {
            (Tok::Object, Tok::Ident(n)) => Some(n.clone()),
            (Tok::Ident(k), Tok::Ident(n)) if matches!(k.as_str(), "class" | "trait" | "enum") => {
                Some(n.clone())
            }
            _ => None,
        })
        .collect()
}

/// The generic `def`s of a token stream that take an implicit clause or a
/// context bound, by name, and each `object` whose `apply` is one.
///
/// Only a call of these keeps its written type arguments (`decode[User](s)`,
/// `Monoid[A]`), which select the instance; see [`TYPE_APPLY`].
fn scan_instance_defs(toks: &[Token]) -> HashSet<String> {
    let kind = |i: usize| toks.get(i).map(|t| &t.kind);
    // The index after the bracket group opening at `i`.
    let past_group = |mut i: usize| {
        let mut depth = 0usize;
        while i < toks.len() {
            match kind(i) {
                Some(Tok::LBracket | Tok::LParen) => depth += 1,
                Some(Tok::RBracket | Tok::RParen) => depth -= 1,
                _ => {}
            }
            i += 1;
            if depth == 0 {
                break;
            }
        }
        i
    };
    let mut found = HashSet::new();
    let mut opening = None;
    let mut owners: Vec<Option<String>> = Vec::new();
    for i in 0..toks.len() {
        match kind(i) {
            Some(Tok::Object) => {
                if let Some(Tok::Ident(n)) = kind(i + 1) {
                    opening = Some(n.clone());
                }
            }
            Some(Tok::LBrace) => owners.push(opening.take()),
            Some(Tok::RBrace) => {
                owners.pop();
            }
            Some(Tok::Def) if matches!(kind(i + 2), Some(Tok::LBracket)) => {
                let Some(Tok::Ident(name)) = kind(i + 1) else {
                    continue;
                };
                let mut at = past_group(i + 2);
                let mut takes_instance = (i + 2..at).any(|j| matches!(kind(j), Some(Tok::Colon)));
                while matches!(kind(at), Some(Tok::LParen)) {
                    takes_instance |= matches!(kind(at + 1), Some(Tok::Ident(w)) if w == "implicit" || w == "using");
                    at = past_group(at);
                }
                if takes_instance {
                    found.insert(name.clone());
                    if let ("apply", Some(Some(owner))) = (name.as_str(), owners.last()) {
                        found.insert(owner.clone());
                    }
                }
            }
            _ => {}
        }
    }
    found
}

/// The `enum`s of a token stream and their case names, in declaration order.
///
/// A case is a `case` at the top brace level of the enum body: `case Red,
/// Green` names two, `case Circle(r: Double)` one. A `case` nested deeper is a
/// `match` arm inside one of the enum's methods and is not a case of the enum.
fn scan_enums(toks: &[Token]) -> HashMap<String, Vec<String>> {
    let mut enums = HashMap::new();
    let kind = |i: usize| toks.get(i).map(|t| &t.kind);
    let mut i = 0;
    while i < toks.len() {
        let (Some(Tok::Ident(kw)), Some(Tok::Ident(name))) = (kind(i), kind(i + 1)) else {
            i += 1;
            continue;
        };
        if kw != "enum" {
            i += 1;
            continue;
        }
        let mut j = i + 2;
        while j < toks.len() && !matches!(kind(j), Some(Tok::LBrace)) {
            j += 1;
        }
        let mut cases = Vec::new();
        let mut depth = 0usize;
        while j < toks.len() {
            match kind(j) {
                Some(Tok::LBrace) => depth += 1,
                Some(Tok::RBrace) => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Some(Tok::Case) if depth == 1 => {
                    while let Some(Tok::Ident(c)) = kind(j + 1) {
                        cases.push(c.clone());
                        if matches!(kind(j + 2), Some(Tok::Comma)) {
                            j += 2;
                        } else {
                            break;
                        }
                    }
                }
                _ => {}
            }
            j += 1;
        }
        enums.insert(name.clone(), cases);
        i = j;
    }
    enums
}

/// How many value-parameter clauses each `def` name of a token stream declares,
/// as every count seen for it (`def f(a: Int)(b: Int)` is 2).
fn scan_def_clauses(toks: &[Token]) -> HashMap<String, HashSet<usize>> {
    let kind = |i: usize| toks.get(i).map(|t| &t.kind);
    let mut out: HashMap<String, HashSet<usize>> = HashMap::new();
    for i in 0..toks.len() {
        let (Some(Tok::Def), Some(Tok::Ident(name))) = (kind(i), kind(i + 1)) else {
            continue;
        };
        let (mut j, mut depth, mut clauses) = (i + 2, 0usize, 0usize);
        loop {
            match kind(j) {
                Some(open @ (Tok::LParen | Tok::LBracket)) => {
                    clauses += usize::from(depth == 0 && *open == Tok::LParen);
                    depth += 1;
                }
                Some(Tok::RParen | Tok::RBracket) => depth = depth.saturating_sub(1),
                Some(_) if depth > 0 => {}
                _ => break,
            }
            j += 1;
        }
        out.entry(name.clone()).or_default().insert(clauses);
    }
    out
}

/// How many argument clauses the library member `name` takes, for the members
/// whose result a program commonly applies in place (`xs.map(f)(0)`,
/// `m.groupBy(k)("a")`). A member with an implicit clause a program may write
/// out (`sortBy(f)(ord)`) is not listed.
fn library_clauses(name: &str) -> Option<usize> {
    Some(match name {
        "map" | "flatMap" | "filter" | "filterNot" | "withFilter" | "collect" | "take" | "drop"
        | "takeRight" | "dropRight" | "takeWhile" | "dropWhile" | "zip" | "zipAll" | "sortWith"
        | "updated" | "patch" | "slice" | "padTo" | "diff" | "intersect" | "appended"
        | "prepended" | "appendedAll" | "prependedAll" | "concat" | "groupBy" | "distinctBy"
        | "tapEach" | "split" | "substring" | "reduce" | "reduceLeft" | "reduceRight"
        | "getOrElse" | "getOrElseUpdate" | "andThen" | "compose" | "orElse" => 1,
        "foldLeft" | "foldRight" | "fold" | "scanLeft" | "scanRight" | "scan" | "groupMap"
        | "fill" | "tabulate" => 2,
        "groupMapReduce" => 3,
        _ => return None,
    })
}

/// The parameter count of the parenthesized function type `ty`, spelled without
/// spaces: `(Int=>Int)` is 1 and `((Int,Int)=>Int)` 2.
fn function_arity(ty: &str) -> usize {
    let inner = ty.strip_prefix('(').unwrap_or(ty);
    let Some(params) = inner.strip_prefix('(') else {
        return 1;
    };
    let (mut depth, mut commas) = (0i32, 0usize);
    for c in params.chars() {
        match c {
            '(' | '[' => depth += 1,
            ')' if depth == 0 => break,
            ')' | ']' => depth -= 1,
            ',' if depth == 0 => commas += 1,
            _ => {}
        }
    }
    match params.starts_with(')') {
        true => 0,
        false => commas + 1,
    }
}

/// The names of the `def`s a token stream declares with an empty first
/// parameter clause followed by another (`def m()(x: Int)`, `def m[A]()(…)`).
fn scan_empty_first_clause(toks: &[Token]) -> HashSet<String> {
    let kind = |i: usize| toks.get(i).map(|t| &t.kind);
    let mut out = HashSet::new();
    for i in 0..toks.len() {
        let (Some(Tok::Def), Some(Tok::Ident(name))) = (kind(i), kind(i + 1)) else {
            continue;
        };
        let mut j = i + 2;
        if matches!(kind(j), Some(Tok::LBracket)) {
            let mut depth = 0usize;
            while let Some(k) = kind(j) {
                j += 1;
                match k {
                    Tok::LBracket => depth += 1,
                    Tok::RBracket => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ => {}
                }
            }
        }
        if matches!(
            (kind(j), kind(j + 1), kind(j + 2)),
            (Some(Tok::LParen), Some(Tok::RParen), Some(Tok::LParen))
        ) {
            out.insert(name.clone());
        }
    }
    out
}

/// The signature of a conditional given — see [`Parser::conditional_given`].
struct GivenSig {
    name: Option<String>,
    tparams: Vec<String>,
    /// The instances it is built from, as `(name, type)`.
    needs: Vec<(String, String)>,
    ty: String,
}

/// An `extension` clause — see [`Parser::extension_group`].
struct ExtensionGroup {
    tparams: Vec<String>,
    recv_ty: String,
    methods: Vec<Func>,
}

/// What a class or trait body declares — see [`Parser::class_body`].
struct ClassBody {
    body: Vec<Stmt>,
    methods: Vec<Func>,
    field_names: Vec<String>,
}

/// A primary constructor's parameters — see [`Parser::ctor_params`] and the
/// same-named fields of [`ClassDecl`].
#[derive(Default)]
struct CtorParams {
    params: Vec<String>,
    param_tys: Vec<Option<String>>,
    param_by_name: Vec<bool>,
    param_defaults: Vec<Option<Expr>>,
    /// The first list's length when there are several (see
    /// [`ClassDecl::first_list`]).
    first_list: Option<usize>,
    /// The position of the first implicit parameter.
    implicits: Option<usize>,
}

/// The outcome of parsing a top-level `object`: the program entry point, or a
/// singleton object declaration.
enum TopObject {
    /// The entry object — `(object_name, entry-point body)`. Its helper `def`s
    /// were hoisted into `self.funcs`.
    Entry(String, Vec<Stmt>),
    /// A non-entry singleton `object`/`case object`.
    Singleton(ObjectDecl),
}

impl Parser {
    fn peek(&self) -> &Tok {
        &self.toks[self.pos].kind
    }

    /// The token `n` positions ahead of the cursor (`Eof` past the end).
    fn peek_at(&self, n: usize) -> &Tok {
        match self.toks.get(self.pos + n) {
            Some(t) => &t.kind,
            None => &Tok::Eof,
        }
    }

    fn line(&self) -> u32 {
        self.toks[self.pos].line
    }

    fn advance(&mut self) -> Tok {
        let t = self.toks[self.pos].kind.clone();
        if self.pos < self.toks.len() - 1 {
            self.pos += 1;
        }
        t
    }

    fn eat(&mut self, want: &Tok) -> Result<(), String> {
        if std::mem::discriminant(self.peek()) == std::mem::discriminant(want) {
            self.advance();
            Ok(())
        } else {
            Err(format!(
                "scalars: expected {want} but found {} on line {}",
                self.peek(),
                self.line()
            ))
        }
    }

    fn is(&self, t: &Tok) -> bool {
        std::mem::discriminant(self.peek()) == std::mem::discriminant(t)
    }

    /// Consume any run of statement separators (`;` and inferred line breaks).
    fn skip_seps(&mut self) {
        while self.is(&Tok::Newline) || self.is(&Tok::Semi) {
            self.advance();
        }
    }

    /// A compilation unit: `[package/import] (class | object | case class | case
    /// object | top-level `def`/`val`/`var`)*`. Exactly one entry point — an
    /// `object` that `extends App` or declares `def main`, or a `@main def` —
    /// and the rest are sibling declarations.
    ///
    /// Scala 3 collects the top-level `def`s and `val`s of `Foo.scala` into a
    /// synthetic `Foo$package` object; here the `def`s join the same flat
    /// function namespace an entry object's helpers use, and the `val`s become
    /// the entry point's prologue. That ordering is the observable one: a
    /// top-level `val` with a side effect runs BEFORE `@main`'s body, and before
    /// the command line is read at all — `@main def go(i: Int)` above a
    /// `val v = { println("init"); 1 }`, run with a non-numeric argument, prints
    /// `init` and only then the `Illegal command line` diagnostic (Scala 3.8.4,
    /// JDK 26.0.2).
    fn program(&mut self) -> Result<Program, String> {
        self.skip_seps();
        // Skip package/import prologue lines.
        loop {
            match self.peek() {
                Tok::Ident(w) if w == "package" || w == "import" => {
                    self.skip_import_clause();
                    self.skip_seps();
                }
                _ => break,
            }
        }

        let mut entry: Option<(String, Vec<Stmt>)> = None;
        // A `@main def`'s name, and the top-level `val`/`var` statements that
        // must run before whichever entry point this unit has.
        let mut main_fn: Option<String> = None;
        let mut top_stmts: Vec<Stmt> = Vec::new();
        let mut top_level_defs = HashSet::new();
        loop {
            self.skip_seps();
            if self.is(&Tok::Eof) {
                break;
            }
            // An annotation. `@main` marks the next `def` as the entry point;
            // every other annotation is skipped with its optional argument list.
            let mut annotated_main = false;
            while self.is(&Tok::At) {
                self.advance();
                let name = self.ident()?;
                if self.is(&Tok::LParen) {
                    self.skip_paren_group();
                }
                if name == "main" {
                    annotated_main = true;
                }
                self.skip_seps();
            }
            // A top-level `given`, `extension`, `implicit def` or `implicit
            // val` — members of the same synthetic `Foo$package` object a
            // top-level `def` belongs to, and the only declarations here that a
            // SOFT keyword introduces.
            //
            // They have to be recognised before the modifier skip below, which
            // advances over bare identifiers to the next hard declaration
            // keyword. Falling into it did not fail, it MIS-PARSED:
            // `given Sh[Int] with { def s(a: Int) = … }` had its header thrown
            // away and its `def s` read as an ordinary top-level function, so
            // the instance was registered under no type at all and the `using`
            // clause of `show(3)` was filled with the argument instead.
            // Measured: the reference prints `i3` where this reported
            // `value s is not a member of Int`. A top-level `extension` lost its
            // receiver the same way — `3.dbl` reported `value dbl is not a
            // member of Int` — and a top-level `implicit val` never reached the
            // implicit scope. Inside an `object` body all four already worked,
            // which is why nothing had noticed: that path goes through
            // `statement`, which this now shares.
            if self.at_enum_start() {
                self.enum_decl()?;
                continue;
            }
            if self.at_soft_declaration_start() {
                top_stmts.push(self.statement()?);
                continue;
            }
            if self.at_type_decl() {
                self.type_decl()?;
                continue;
            }
            // An `import`/`export` AFTER the prologue — `import Units.*` below
            // the `object Units` it opens. The modifier skip below would step
            // over it token by token to the next declaration keyword, which
            // dropped the import (its names read `null`) and, when an `@main`
            // followed, the annotation with it (`no entry point`).
            if matches!(self.peek(), Tok::Ident(w) if w == "import" || w == "export") {
                self.skip_import_clause();
                continue;
            }
            // Leading modifiers (`final`, `sealed`, `abstract`, …) arrive as
            // bare idents; skip to the declaration keyword.
            while !self.is(&Tok::Eof) && !self.at_declaration_start() {
                self.advance();
            }
            if self.is(&Tok::Eof) {
                break;
            }
            // A top-level `def`: a member of the synthetic `Foo$package` object,
            // which this frontend flattens into the shared function namespace.
            if self.is(&Tok::Def) {
                let f = self.parse_def()?;
                if annotated_main {
                    if main_fn.is_some() {
                        return Err("scalars: two `@main` methods in one file (Scala needs \
                             `--main-class` to choose between them)"
                            .to_string());
                    }
                    main_fn = Some(f.name.clone());
                }
                top_level_defs.insert(f.name.clone());
                self.funcs.push(f);
                continue;
            }
            // A top-level `val`/`var`: part of the same synthetic object, and its
            // initializer runs before the entry point.
            if self.is(&Tok::Val) || self.is(&Tok::Var) {
                top_stmts.push(self.statement()?);
                continue;
            }
            // `case` prefix → `case class` / `case object`.
            let line = self.line();
            let is_case = if self.is(&Tok::Case) {
                self.advance();
                true
            } else {
                false
            };
            if self.is(&Tok::Object) {
                match self.object_decl(is_case)? {
                    TopObject::Entry(name, body) => {
                        if entry.is_some() {
                            return Err(
                                "scalars: multiple entry objects (`extends App` / `def main`)"
                                    .to_string(),
                            );
                        }
                        entry = Some((name, body));
                    }
                    TopObject::Singleton(obj) => self.declare_object(obj, line)?,
                }
            } else if matches!(self.peek(), Tok::Ident(w) if w == "class" || w == "trait") {
                let is_trait = matches!(self.peek(), Tok::Ident(w) if w == "trait");
                let c = self.class_decl(is_case, is_trait)?;
                self.declare_class(c, line)?;
            } else if !self.is(&Tok::Eof) {
                return Err(format!(
                    "scalars: expected a top-level `object`/`class` declaration, found {} on line {}",
                    self.peek(),
                    self.line()
                ));
            }
        }

        let entry_is_object = entry.is_some();
        let (object_name, body) = match (entry, main_fn) {
            (Some(_), Some(_)) => {
                return Err(
                    "scalars: this file has both an entry object and a `@main` method \
                            (Scala needs `--main-class` to choose between them)"
                        .to_string(),
                )
            }
            (Some((name, body)), None) => (name, body),
            // The `@main` entry: bind each parameter from the command line, in
            // declaration order, then call the method.
            (None, Some(name)) => {
                let call = self.main_call(&name)?;
                (name, vec![call])
            }
            (None, None) => {
                return Err(
                    "scalars: no entry point (`extends App`, `def main(args: Array[String])` \
                     or `@main def`)"
                        .to_string(),
                )
            }
        };
        // The synthetic object's `val`s initialize before the entry point runs.
        top_stmts.extend(body);
        crate::export::expand(
            std::mem::take(&mut self.exports),
            &mut self.classes,
            &mut self.objects,
        )?;
        Ok(Program {
            object_name,
            entry_is_object,
            top_level_defs,
            main: top_stmts,
            functions: {
                let mut fs = std::mem::take(&mut self.funcs);
                split_overloads(&mut fs);
                fs
            },
            classes: std::mem::take(&mut self.classes),
            objects: std::mem::take(&mut self.objects),
            imports: std::mem::take(&mut self.imports),
            import_wildcards: std::mem::take(&mut self.wildcards),
            implicits: std::mem::take(&mut self.implicits),
            block_givens: std::mem::take(&mut self.block_givens),
            extensions: std::mem::take(&mut self.extensions),
            member_extensions: std::mem::take(&mut self.member_extensions),
            class_tparams: std::mem::take(&mut self.class_tparams),
            implicit_classes: std::mem::take(&mut self.implicit_classes),
            cond_givens: std::mem::take(&mut self.cond_givens),
            ctor_implicits: std::mem::take(&mut self.ctor_implicits),
            conversions: std::mem::take(&mut self.conversions),
            jvm_prefixes: std::mem::take(&mut self.jvm_prefixes),
            member_types: std::mem::take(&mut self.member_types),
            local_types: std::mem::take(&mut self.local_types),
            self_aliases: std::mem::take(&mut self.self_aliases),
            self_types: std::mem::take(&mut self.self_types),
            parent_types: std::mem::take(&mut self.parent_types),
            func_owners: std::mem::take(&mut self.func_owners),
        })
    }

    /// The call a `@main` method's generated entry point makes: one
    /// [`Expr::MainArg`] per declared parameter, in order.
    ///
    /// Scala reads each parameter through a `CommandLineParser.FromString[T]`
    /// given instance, so a parameter whose type has none is a COMPILE error
    /// there — `@main def go(c: Char)` is rejected with "No given instance of
    /// type scala.util.CommandLineParser.FromString[Char]". The types that do
    /// have one and that this frontend can represent are refused here for the
    /// same reason rather than being approximated: `Float` is not a distinct
    /// type here (see `BUGS.md`), so reading one would answer `Double`'s
    /// rendering for a value that needs more than a `Float`'s digits.
    fn main_call(&mut self, name: &str) -> Result<Stmt, String> {
        let line = self.line();
        let func = self
            .funcs
            .iter()
            .find(|f| f.name == name)
            .expect("the `@main` def was just pushed");
        let mut args = Vec::with_capacity(func.params.len());
        for (i, sig) in func.sig.iter().enumerate() {
            let ty = sig.ty.clone().ok_or_else(|| {
                format!("scalars: `@main def {name}` needs a type on every parameter")
            })?;
            if !matches!(
                ty.as_str(),
                "Int" | "Long" | "Double" | "Boolean" | "String" | "Byte" | "Short"
            ) {
                return Err(format!(
                    "scalars: `@main def {name}` cannot read a `{ty}` from the command line"
                ));
            }
            // A repeated last parameter (`rest: String*`) takes every argument
            // left, passed on as a spread so the `def` sees its own `Seq`.
            if sig.vararg {
                args.push(Expr::Collection {
                    targs: Vec::new(),
                    ctor: SPREAD.to_string(),
                    elems: vec![Expr::MainArg {
                        index: i,
                        ty,
                        rest: true,
                    }],
                });
                break;
            }
            args.push(Expr::MainArg {
                index: i,
                ty,
                rest: false,
            });
        }
        Ok(Stmt {
            kind: StmtKind::Expr(Expr::Call {
                name: name.to_string(),
                args,
                line,
            }),
            line,
        })
    }

    /// Parse an `object`/`case object` declaration (cursor on `object`). Returns
    /// the program entry if it `extends App` or declares `def main`, otherwise a
    /// singleton declaration.
    fn object_decl(&mut self, is_case: bool) -> Result<TopObject, String> {
        let enclosing = match self.toks.get(self.pos + 1).map(|t| &t.kind) {
            Some(Tok::Ident(n)) => Some(n.clone()),
            _ => None,
        };
        // `implicit object IS extends Show[Int]` is a given of each parent.
        let given_tys = if self.preceded_by_implicit(self.pos) {
            self.object_parent_types()
        } else {
            Vec::new()
        };
        let implicits_before = self.implicits.len();
        let cond_before = self.cond_givens.len();
        let conv_before = self.conversions.len();
        let depth = self.type_path.len();
        self.type_path.extend(enclosing);
        let first = self.declared.len();
        let r = self.object_decl_inner(is_case);
        self.type_path.truncate(depth);
        if let Ok(TopObject::Singleton(o)) = &r {
            self.own_declared(&o.name.clone(), first);
            // An `implicit val` / `given x: T = …` MEMBER of a singleton is a
            // field of that object, not a name in the caller's scope: reached
            // from outside as `Obj.x`. That is how a companion's instance
            // (`object Monoid { implicit val intM: Monoid[Int] = … }`) is
            // supplied to a `using Monoid[Int]` clause anywhere — the
            // companion is part of the type's implicit scope (SLS 7.2). A
            // `given … with { … }` member is its own top-level object and
            // stays unqualified.
            for entry in &mut self.implicits[implicits_before..] {
                let is_field = o
                    .body
                    .iter()
                    .any(|s| matches!(&s.kind, StmtKind::Local { name, .. } if *name == entry.0));
                if is_field {
                    entry.0 = format!("{}.{}", o.name, entry.0);
                }
            }
            for given in &mut self.cond_givens[cond_before..] {
                if given.is_def && o.methods.iter().any(|m| m.name == given.name) {
                    given.name = format!("{}.{}", o.name, given.name);
                }
            }
            for conv in &mut self.conversions[conv_before..] {
                if !conv.is_value && o.methods.iter().any(|m| m.name == conv.via) {
                    conv.via = format!("{}.{}", o.name, conv.via);
                }
            }
            for ty in given_tys {
                self.implicits.push((o.name.clone(), ty));
            }
        }
        r
    }

    fn object_decl_inner(&mut self, is_case: bool) -> Result<TopObject, String> {
        self.eat(&Tok::Object)?;
        let name = self.ident()?;
        // `extends Parent with Trait …`. `App` selects the run-the-body entry
        // form; any other supertype list is a mixin on the singleton.
        let (parents, super_args) = self.parents_clause(&name)?;
        let app_mode = parents.iter().any(|p| p == "App");
        // A bodyless singleton (`case object Red extends Color`) is the ADT
        // idiom and has no braces at all.
        if !self.is(&Tok::LBrace) {
            return Ok(TopObject::Singleton(ObjectDecl {
                name,
                is_case,
                parents,
                body: Vec::new(),
                super_args,
                methods: Vec::new(),
            }));
        }
        self.eat(&Tok::LBrace)?;
        self.self_type(&name)?;

        if app_mode {
            // The whole object body is the program; any `def` inside is hoisted
            // into `self.funcs` by `block`.
            let body = self.block()?;
            return Ok(TopObject::Entry(name, body));
        }

        // Scan members into defs / body statements / an optional `main`.
        let mut defs = Vec::new();
        let mut body = Vec::new();
        let mut main = None;
        self.skip_seps();
        while !self.is(&Tok::RBrace) && !self.is(&Tok::Eof) {
            let lazy = self.skip_member_modifiers();
            let implicit = self.preceded_by_implicit(self.pos);
            // `given …` and `extension (x: T) …` are members too, and enter the
            // implicit scope / the extension table exactly as they do in an
            // `extends App` body. They were skipped as unknown members, so a
            // `using` clause in a `def main` object found nothing.
            if self.at_soft_declaration_start() {
                body.push(self.statement()?);
                self.skip_seps();
                continue;
            }
            if self.at_export() {
                self.export_clause(&name, true)?;
                self.skip_seps();
                continue;
            }
            // `type T = …` / `opaque type T = …` — the alias is recorded so the
            // object's members (an `extension (m: T)` above all) and an
            // `import O._` user read `T` as what it stands for.
            if self.at_type_decl() {
                self.type_decl()?;
                self.skip_seps();
                continue;
            }
            // A class, trait or object declared inside the object is a member
            // type; it joins the flat namespace the way one declared in an
            // `extends App` body or a block does. It was skipped, so a
            if self.at_enum_start() {
                self.enum_decl()?;
                self.skip_seps();
                continue;
            }
            // `def main` object's own `case class` was `not found`.
            if self.at_nested_declaration() {
                self.nested_declaration()?;
                self.skip_seps();
                continue;
            }
            if self.is(&Tok::Def) {
                if let Some(m) = self.try_main()? {
                    main = Some(m);
                } else if implicit {
                    let f = self.implicit_def()?;
                    defs.push(f);
                } else {
                    defs.push(self.parse_def()?);
                }
            } else if self.is(&Tok::Val) || self.is(&Tok::Var) {
                let mut stmt = self.statement()?;
                // The modifier loop above consumed `lazy`, so the statement
                // parser never saw it: an object's `lazy val` initialized
                // eagerly, printing its side effects before `main` ran.
                if let StmtKind::Local { is_lazy, .. } = &mut stmt.kind {
                    *is_lazy |= lazy;
                }
                if implicit {
                    self.register_implicit_local(&stmt.kind);
                }
                body.push(stmt);
            } else {
                // Any other statement is part of the object's initializer and
                // runs with it, in declaration order (`println("init")`). A
                // member this parser has no statement form for is skipped, as
                // every non-`val` member used to be.
                let save = self.pos;
                match self.statement() {
                    Ok(stmt) => body.push(stmt),
                    Err(_) => {
                        self.pos = save;
                        self.skip_member()?;
                    }
                }
            }
            self.skip_seps();
        }
        self.eat(&Tok::RBrace)?;

        if let Some(main) = main {
            // Entry object via `def main`: its helper `def`s join the flat
            // function namespace, and its `val`/`var`s are the object's fields,
            // initialized — in declaration order — before `main` runs, as the
            // object's static initializer does. They were dropped, so every
            // read of one answered `null`.
            self.funcs.extend(defs);
            self.import_exports(&name);
            body.extend(main);
            Ok(TopObject::Entry(name, body))
        } else {
            // A singleton's `lazy val` is a memoizing method (see
            // [`Self::lazy_member`]), so it initializes on first read rather
            // than with the object.
            let mut defs = defs;
            split_overloads(&mut defs);
            let body = if parents.iter().any(|p| p == "Enumeration") {
                let (stmts, members) = enumeration_members(&name, body);
                defs.extend(members);
                stmts
            } else {
                body
            };
            let mut prelude = Vec::new();
            let mut kept = Vec::new();
            for st in body {
                match Self::lazy_member(&st, false) {
                    Some((pre, f)) => {
                        prelude.extend(pre);
                        defs.push(f);
                    }
                    None => kept.push(st),
                }
            }
            prelude.extend(kept);
            let body = prelude;
            Ok(TopObject::Singleton(ObjectDecl {
                name,
                is_case,
                parents,
                body,
                super_args,
                methods: defs,
            }))
        }
    }

    /// Parse a `class`/`case class` declaration (cursor on the `class` ident).
    /// The primary constructor's parameters become instance fields; the class
    /// body's `val`/`var` declarations become further fields (initialized by the
    /// constructor) and its `def`s become methods.
    fn class_decl(&mut self, is_case: bool, is_trait: bool) -> Result<ClassDecl, String> {
        let start = self.pos;
        // The class's own type parameters, read ahead without consuming them: an
        // implicit class's receiver may be one (`implicit class Twice[A](a: A)`).
        let tparams = if self.preceded_by_implicit(start) {
            self.advance(); // `class`
            self.advance(); // its name
            let (names, _) = self.type_param_clause()?;
            self.pos = start;
            names
        } else {
            Vec::new()
        };
        let decl = self.class_decl_inner(is_case, is_trait)?;
        if self.preceded_by_implicit(start) {
            self.implicit_class_extensions(&decl, &tparams);
        }
        Ok(decl)
    }

    /// Whether the modifiers before the `class` at token `start` include
    /// `implicit`. Every caller has already stepped over them, so they are read
    /// back from the token stream.
    fn preceded_by_implicit(&self, start: usize) -> bool {
        self.toks[..start]
            .iter()
            .rev()
            .take_while(|t| {
                matches!(&t.kind, Tok::Ident(w) if matches!(w.as_str(),
                    "implicit" | "final" | "private" | "protected" | "sealed" | "open"))
            })
            .any(|t| matches!(&t.kind, Tok::Ident(w) if w == "implicit"))
    }

    /// `implicit class Rich(n: Int) { def m = … }` — Scala 2's way of adding
    /// methods to an existing type, which is what an `extension (n: Int)`
    /// declares in Scala 3. Each method is registered as that extension, with
    /// the constructor parameter as its receiver; the class itself stays
    /// declared, so `new Rich(4).m` works too.
    fn implicit_class_extensions(&mut self, decl: &ClassDecl, tparams: &[String]) {
        self.implicit_classes.push(decl.name.clone());
        let ([recv_name], [Some(recv_ty)]) = (decl.params.as_slice(), decl.param_tys.as_slice())
        else {
            return;
        };
        for m in &decl.methods {
            let mut f = m.clone();
            let hoisted = format!("extension${}${}", base_type_name(recv_ty), f.name);
            self.extensions.push((
                extension_receiver_key(recv_ty, tparams),
                f.name.clone(),
                hoisted.clone(),
            ));
            f.type_params.splice(0..0, tparams.iter().cloned());
            f.params.insert(0, recv_name.clone());
            f.sig.insert(
                0,
                ParamSig {
                    ty: Some(recv_ty.clone()),
                    ..ParamSig::default()
                },
            );
            self.func_owners
                .insert(hoisted.clone(), self.type_path.clone());
            f.name = hoisted;
            self.funcs.push(f);
        }
    }

    fn class_decl_inner(&mut self, is_case: bool, is_trait: bool) -> Result<ClassDecl, String> {
        self.advance(); // `class` / `trait`
        let name = self.ident()?;
        let (tparams, bounds) = self.type_param_clause()?;
        self.class_tparams.insert(name.clone(), tparams.clone());
        // The primary constructor's own access modifier — `class W private
        // (n: Int)` — restricts who may call `new`, which only the reference's
        // type checker enforces; a program it accepts runs the same without it.
        if matches!(self.peek(), Tok::Ident(w) if w == "private" || w == "protected") {
            self.advance();
            if self.is(&Tok::LBracket) {
                self.skip_bracket_group();
            }
        }
        // Primary-constructor parameters (all become fields).
        let CtorParams {
            params,
            param_tys,
            param_by_name,
            param_defaults,
            first_list,
            ..
        } = self.ctor_params(&name, tparams.clone(), bounds)?;
        // `extends Parent[(args)] [with T]*`.
        let (parents, super_args) = self.parents_clause(&name)?;
        self.skip_derives_clause();
        let ClassBody {
            body,
            methods,
            field_names,
        } = self.class_body(&name, is_trait, &tparams, &params)?;
        Ok(ClassDecl {
            name,
            is_case,
            is_trait,
            parents,
            super_args,
            params,
            param_by_name,
            param_tys,
            param_defaults,
            first_list,
            body,
            field_names,
            methods,
            captures: Vec::new(),
        })
    }

    /// A member `lazy val z: T = e` as the memoizing zero-argument method the
    /// reference compiles it to: a flag and a value slot (the returned prelude,
    /// declared ahead of every initializer so an early read still finds them)
    /// and `def z = { if (!flag) { value = e; flag = true }; value }`. Unlike the
    /// statement-level lazy cell, a member is reached through its object, so the
    /// initializer must run on first READ and see the fields as they are then.
    fn lazy_member(stmt: &Stmt, lazy_modifier: bool) -> Option<(Vec<Stmt>, Func)> {
        let StmtKind::Local {
            is_lazy,
            is_val: true,
            ty,
            name,
            init: Some(init),
        } = &stmt.kind
        else {
            return None;
        };
        if !*is_lazy && !lazy_modifier {
            return None;
        }
        let line = stmt.line;
        let (flag, slot) = (format!("{name}$lzf"), format!("{name}$lzv"));
        let mk = |kind: StmtKind| Stmt { line, kind };
        let prelude = vec![
            mk(StmtKind::Local {
                is_val: false,
                is_lazy: false,
                ty: Some("Boolean".to_string()),
                name: flag.clone(),
                init: Some(Expr::Bool(false)),
            }),
            mk(StmtKind::Local {
                is_val: false,
                is_lazy: false,
                ty: ty.clone(),
                name: slot.clone(),
                init: None,
            }),
        ];
        let force = mk(StmtKind::If {
            cond: Expr::Unary {
                op: UnOp::Not,
                rhs: Box::new(Expr::Var(flag.clone())),
            },
            then: vec![
                mk(StmtKind::Assign {
                    name: slot.clone(),
                    op: AssignOp::Assign,
                    value: init.clone(),
                }),
                mk(StmtKind::Assign {
                    name: flag,
                    op: AssignOp::Assign,
                    value: Expr::Bool(true),
                }),
            ],
            els: Vec::new(),
        });
        let func = Func {
            name: name.clone(),
            params: Vec::new(),
            sig: Vec::new(),
            type_params: Vec::new(),
            ret_ty: ty.clone(),
            captured: 0,
            body: vec![force, mk(StmtKind::Expr(Expr::Var(slot)))],
            is_abstract: false,
        };
        Some((prelude, func))
    }

    /// Make the types declared since `first` members of the type `owner`.
    fn own_declared(&mut self, owner: &str, first: usize) {
        let types = self.declared.split_off(first);
        if !types.is_empty() {
            self.member_types
                .entry(owner.to_string())
                .or_default()
                .extend(types);
        }
    }

    /// The self-type clause opening a template body, when there is one: `self
    /// =>`, `this: Animal =>` or `me: Animal with Loud =>`. The type's members
    /// are in scope in the body; that every instance has them is the reference's
    /// checker's business. A name other than `this` is an alias for the instance.
    fn self_type(&mut self, owner: &str) -> Result<(), String> {
        let start = self.pos;
        self.skip_seps();
        if let Tok::Ident(alias) = self.peek().clone() {
            self.advance();
            let mut types = Vec::new();
            if self.is(&Tok::Colon) {
                loop {
                    self.advance();
                    types.push(base_type_name(&self.type_ref_inner(false, true, true)?));
                    let more = matches!(self.peek(), Tok::Ident(w) if w == "with")
                        || self.is(&Tok::Op("&".to_string()));
                    if !more {
                        break;
                    }
                }
            }
            if self.is(&Tok::FatArrow) {
                self.advance();
                if !types.is_empty() {
                    self.self_types.insert(owner.to_string(), types);
                }
                if alias != "this" && alias != "_" {
                    self.self_aliases.insert(owner.to_string(), alias);
                }
                return Ok(());
            }
        }
        self.pos = start;
        Ok(())
    }

    /// A class or trait body, when the cursor is on its `{` (empty otherwise):
    /// `def`s become methods, `val`/`var`s fields plus constructor statements,
    /// anything else a constructor side-effect statement. Answers the body,
    /// the methods and every field name, constructor `params` first.
    fn class_body(
        &mut self,
        name: &str,
        is_trait: bool,
        tparams: &[String],
        params: &[String],
    ) -> Result<ClassBody, String> {
        let depth = self.type_path.len();
        self.type_path.push(name.to_string());
        let outer_aliases = self.type_aliases.clone();
        let mut body = Vec::new();
        let mut methods = Vec::new();
        let mut lazy_prelude: Vec<Stmt> = Vec::new();
        let mut field_names = params.to_vec();
        let first = self.declared.len();
        if self.is(&Tok::LBrace) {
            self.advance();
            self.self_type(name)?;
            self.skip_seps();
            while !self.is(&Tok::RBrace) && !self.is(&Tok::Eof) {
                let lazy = self.skip_member_modifiers();
                if self.is(&Tok::Def) && matches!(self.peek_at(1), Tok::Ident(w) if w == "this") {
                    let line = self.line();
                    let aux = self.parse_def()?;
                    self.auxiliary_ctor(name, aux, &mut methods, line)?;
                } else if self.is(&Tok::Def) {
                    methods.push(self.parse_def()?);
                } else if self.at_export() {
                    self.export_clause(name, false)?;
                } else if self.at_extension() {
                    methods.extend(self.member_extension(name, tparams)?);
                } else if self.at_enum_start() {
                    self.enum_decl()?;
                } else if self.at_nested_declaration() {
                    self.nested_declaration()?;
                } else {
                    let st = self.statement()?;
                    if let Some((pre, f)) = Self::lazy_member(&st, lazy) {
                        for p in &pre {
                            if let StmtKind::Local { name, .. } = &p.kind {
                                field_names.push(name.clone());
                            }
                        }
                        lazy_prelude.extend(pre);
                        methods.push(f);
                        self.skip_seps();
                        continue;
                    }
                    match &st.kind {
                        // An initializer-less `val` in a trait is an abstract
                        // member: it names a field the mixing class must supply,
                        // so it joins `field_names` but contributes no
                        // constructor statement.
                        StmtKind::Local {
                            name, init: None, ..
                        } if is_trait => field_names.push(name.clone()),
                        StmtKind::Local { name, .. } => {
                            field_names.push(name.clone());
                            body.push(st);
                        }
                        _ => body.push(st),
                    }
                }
                self.skip_seps();
            }
            self.eat(&Tok::RBrace)?;
        }
        self.own_declared(name, first);
        lazy_prelude.extend(body);
        self.type_aliases = outer_aliases;
        split_overloads(&mut methods);
        self.type_path.truncate(depth);
        Ok(ClassBody {
            body: lazy_prelude,
            methods,
            field_names,
        })
    }

    /// An AUXILIARY constructor, `def this(ps) = { this(args); rest }`, lowered
    /// to a function and a method:
    ///
    /// - `Class$this$N(ps)` (`N` the parameter count) builds the instance with
    ///   `new Class(args)` — the primary constructor, or another auxiliary one
    ///   chosen the same way by argument count — then runs `rest` on it and
    ///   answers it. `new Class(…)` reaches this function whenever its argument
    ///   count is not the primary constructor's.
    /// - `$auxinit$N(ps)` holds `rest` as a method of the class, so it reads
    ///   and assigns the new instance's fields as `this`. Omitted when `rest` is
    ///   empty, as in the common `def this(n: Int) = this(n, n)`.
    ///
    /// Scala requires the self-invocation to come first, which is what makes
    /// this split exact: nothing of the body can run before the instance exists.
    fn auxiliary_ctor(
        &mut self,
        class: &str,
        aux: Func,
        methods: &mut Vec<Func>,
        line: u32,
    ) -> Result<(), String> {
        let (first, rest) = aux.body.split_first().ok_or_else(|| {
            format!("scalars: an auxiliary constructor must start with `this(…)` (line {line})")
        })?;
        let StmtKind::Expr(Expr::Call { name, args, .. }) = &first.kind else {
            return Err(format!(
                "scalars: an auxiliary constructor must start with `this(…)` (line {line})"
            ));
        };
        if name != "this" {
            return Err(format!(
                "scalars: an auxiliary constructor must start with `this(…)` (line {line})"
            ));
        }
        let arity = aux.params.len();
        let instance = "$aux_self".to_string();
        let stmt = |kind: StmtKind| Stmt { line, kind };
        let mut body = vec![stmt(StmtKind::Local {
            is_val: true,
            is_lazy: false,
            ty: None,
            name: instance.clone(),
            init: Some(Expr::New {
                name: class.to_string(),
                args: args.clone(),
                line,
            }),
        })];
        if !rest.is_empty() {
            let init = format!("$auxinit${arity}");
            methods.push(Func {
                name: init.clone(),
                body: rest.to_vec(),
                ret_ty: None,
                ..aux.clone()
            });
            body.push(stmt(StmtKind::Expr(Expr::Method {
                recv: Box::new(Expr::Var(instance.clone())),
                name: init,
                args: aux.params.iter().cloned().map(Expr::Var).collect(),
                line,
            })));
        }
        body.push(stmt(StmtKind::Expr(Expr::Var(instance))));
        self.funcs.push(Func {
            name: aux_ctor_name(class, arity),
            body,
            ret_ty: None,
            ..aux
        });
        Ok(())
    }

    /// A primary constructor's `( … )` clause, when the cursor is on one; empty
    /// otherwise. Shared by `class` and by an `enum`'s parameterized `case`.
    fn ctor_params(
        &mut self,
        class: &str,
        tparams: Vec<String>,
        bounds: Vec<ContextBound>,
    ) -> Result<CtorParams, String> {
        let mut out = CtorParams::default();
        // Every parameter list joins the one field list; the length of the
        // first is kept when there are more (see [`ClassDecl::first_list`]).
        let mut lists = 0;
        while self.is(&Tok::LParen) {
            if lists == 1 {
                out.first_list = Some(out.params.len());
            }
            if matches!(self.peek_at(1), Tok::Ident(w) if w == "implicit" || w == "using") {
                out.implicits = Some(out.params.len());
            }
            self.ctor_param_list(&mut out)?;
            lists += 1;
        }
        // A context bound is one more implicit parameter, after every other.
        for (i, bound) in bounds.into_iter().enumerate() {
            if lists > 0 {
                out.first_list.get_or_insert(out.params.len());
            }
            out.implicits.get_or_insert(out.params.len());
            out.params
                .push(bound.name.unwrap_or_else(|| format!("evidence${}", i + 1)));
            out.param_tys.push(Some(bound.ty));
            out.param_by_name.push(false);
            out.param_defaults.push(None);
        }
        if let Some(first) = out.implicits {
            let clause = CtorImplicits {
                first,
                tparams,
                param_tys: out.param_tys.clone(),
            };
            self.ctor_implicits.insert(class.to_string(), clause);
        }
        Ok(out)
    }

    /// One parenthesized primary-constructor parameter list, appended to `out`.
    fn ctor_param_list(&mut self, out: &mut CtorParams) -> Result<(), String> {
        self.advance();
        self.skip_seps();
        while !self.is(&Tok::RParen) && !self.is(&Tok::Eof) {
            // Optional `val`/`var`/modifier before the parameter name.
            loop {
                let modifier = matches!(self.peek(), Tok::Ident(w)
                    if matches!(w.as_str(), "private" | "protected" | "override" | "final" | "implicit" | "using"))
                    && matches!(
                        self.peek_at(1),
                        Tok::Ident(_) | Tok::Val | Tok::Var | Tok::LBracket
                    );
                if !modifier && !self.is(&Tok::Val) && !self.is(&Tok::Var) {
                    break;
                }
                self.advance();
                // `private[scope]`.
                if modifier && self.is(&Tok::LBracket) {
                    self.skip_bracket_group();
                }
            }
            let pname = self.ident()?;
            let mut pty = None;
            let mut by_name = false;
            if self.is(&Tok::Colon) {
                self.advance();
                // `x: => Int` — a by-name constructor parameter, read the
                // same way `parse_def` reads one: `type_ref` folds the arrow
                // into the type string, so the leading `=>` is the marker.
                by_name = self.is(&Tok::FatArrow);
                pty = Some(self.type_ref()?);
                // `xs: Int*` — a repeated parameter; the star stays on the
                // recorded type so the constructor call can pack its arguments.
                if self.is(&Tok::Star) {
                    self.advance();
                    pty = pty.map(|t| format!("{t}*"));
                }
            }
            out.param_tys.push(pty);
            out.param_by_name.push(by_name);
            // `x: Int = 0` — a default, kept unevaluated so the
            // construction can splice it exactly where Scala evaluates it.
            let mut pdefault = None;
            if self.is(&Tok::Assign) {
                self.advance();
                self.skip_seps();
                pdefault = Some(self.expression()?);
            }
            out.param_defaults.push(pdefault);
            out.params.push(pname);
            if self.is(&Tok::Comma) {
                self.advance();
                self.skip_seps();
            } else {
                break;
            }
        }
        self.eat(&Tok::RParen)?;
        Ok(())
    }

    /// A Scala 3 `enum` (cursor on the `enum` word), lowered to the declarations
    /// the reference compiles it to: a sealed trait named for the enum carrying
    /// the body's `def`s; a `case object` per singleton case and a `case class`
    /// per parameterized case, each extending it and answering its `ordinal`
    /// (declaration position across ALL cases); and a companion `object` with
    /// `fromOrdinal`, plus `values` and `valueOf` when every case is a
    /// singleton — Scala defines those two only then.
    ///
    /// The cases join the flat type namespace, as a nested declaration does;
    /// the qualified spelling `Color.Red` / `Shape.Circle(1)` / `case
    /// Shape.Circle(r) =>` resolves to them through [`Parser::enums`].
    fn enum_decl(&mut self) -> Result<(), String> {
        let line = self.line();
        self.advance(); // `enum`
        let name = self.ident()?;
        if self.is(&Tok::LBracket) {
            self.skip_bracket_group();
        }
        // `enum Color(val rgb: Int)` — the enum is then an abstract class whose
        // constructor every case calls (`case Red extends Color(0xff0000)`).
        let ctor = if self.is(&Tok::LParen) {
            Some(self.ctor_params(&name, Vec::new(), Vec::new())?)
        } else {
            None
        };
        let (mut parents, _) = self.parents_clause(&name)?;
        self.skip_derives_clause();
        self.eat(&Tok::LBrace)?;
        self.skip_seps();
        let mut methods = Vec::new();
        // (case name, its class when parameterized) in declaration order.
        let mut cases: Vec<(String, Option<ClassDecl>)> = Vec::new();
        // The constructor arguments of each singleton case that passes them, by
        // its index in `cases`.
        // The enum's `val`/`var` members — fields of every case.
        let mut fields: Vec<Stmt> = Vec::new();
        let mut singleton_args: Vec<(usize, Vec<Expr>)> = Vec::new();
        while !self.is(&Tok::RBrace) && !self.is(&Tok::Eof) {
            let lazy = self.skip_member_modifiers();
            if self.is(&Tok::Def) {
                methods.push(self.parse_def()?);
            } else if self.is(&Tok::Val) || self.is(&Tok::Var) {
                let mut stmt = self.statement()?;
                if let StmtKind::Local { is_lazy, .. } = &mut stmt.kind {
                    *is_lazy |= lazy;
                }
                fields.push(stmt);
            } else if self.is(&Tok::Case) {
                self.advance();
                let case_line = self.line();
                let case = self.ident()?;
                if self.is(&Tok::LBracket) {
                    self.skip_bracket_group();
                }
                if self.is(&Tok::LParen) {
                    let CtorParams {
                        params,
                        param_tys,
                        param_by_name,
                        param_defaults,
                        ..
                    } = self.ctor_params(&case, Vec::new(), Vec::new())?;
                    let (mut case_parents, super_args) = self.parents_clause(&case)?;
                    if !case_parents.contains(&name) {
                        case_parents.insert(0, name.clone());
                    }
                    let field_names = params.clone();
                    cases.push((
                        case,
                        Some(ClassDecl {
                            name: String::new(),
                            is_case: true,
                            is_trait: false,
                            parents: case_parents,
                            super_args,
                            params,
                            param_by_name,
                            param_tys,
                            param_defaults,
                            first_list: None,
                            body: Vec::new(),
                            field_names,
                            methods: Vec::new(),
                            captures: Vec::new(),
                        }),
                    ));
                } else {
                    let first = cases.len();
                    cases.push((case, None));
                    while self.is(&Tok::Comma) {
                        self.advance();
                        self.skip_seps();
                        cases.push((self.ident()?, None));
                    }
                    // `case Red extends Color(0xff0000)` — a singleton case passing
                    // the enum's constructor its arguments.
                    if self.is(&Tok::Extends) {
                        let (case_parents, super_args) = self.parents_clause(&cases[first].0)?;
                        if case_parents.first() != Some(&name) || cases.len() != first + 1 {
                            return Err(format!(
                                "scalars: an `enum` case may only extend its own enum (line {case_line})"
                            ));
                        }
                        singleton_args.push((cases.len() - 1, super_args));
                    }
                }
            } else {
                return Err(format!(
                    "scalars: only `case` and `def` members of an `enum` are modelled, found {} (line {})",
                    self.peek(),
                    self.line()
                ));
            }
            self.skip_seps();
        }
        self.eat(&Tok::RBrace)?;

        parents.retain(|p| p != &name);
        let CtorParams {
            params,
            param_tys,
            param_by_name,
            param_defaults,
            ..
        } = ctor.unwrap_or_default();
        self.declare_class(
            ClassDecl {
                name: name.clone(),
                is_case: false,
                // A parameterized enum is an abstract CLASS — it has the
                // constructor its cases call; a plain one is a trait.
                is_trait: params.is_empty(),
                parents,
                super_args: Vec::new(),
                field_names: params
                    .iter()
                    .cloned()
                    .chain(fields.iter().filter_map(|s| match &s.kind {
                        StmtKind::Local { name, .. } => Some(name.clone()),
                        _ => None,
                    }))
                    .collect(),
                params,
                param_by_name,
                param_tys,
                param_defaults,
                first_list: None,
                body: fields,
                methods,
                captures: Vec::new(),
            },
            line,
        )?;
        let all_singletons = cases.iter().all(|(_, c)| c.is_none());
        let mut singletons = Vec::new();
        for (ordinal, (case, class)) in cases.into_iter().enumerate() {
            let ordinal_def = self.snippet_defs(&format!("def ordinal: Int = {ordinal}"))?;
            match class {
                Some(mut c) => {
                    c.name = case;
                    c.methods = ordinal_def;
                    self.declare_class(c, line)?;
                }
                None => {
                    singletons.push((ordinal, case.clone()));
                    let super_args = singleton_args
                        .iter()
                        .find(|(i, _)| *i == ordinal)
                        .map(|(_, a)| a.clone())
                        .unwrap_or_default();
                    self.declare_object(
                        ObjectDecl {
                            name: case,
                            is_case: true,
                            parents: vec![name.clone()],
                            body: Vec::new(),
                            super_args,
                            methods: ordinal_def,
                        },
                        line,
                    )?;
                }
            }
        }
        // The companion's members, written as the Scala the reference
        // generates for them and parsed like any other source.
        let arms = |key: &dyn Fn(usize, &str) -> String| {
            singletons
                .iter()
                .map(|(o, c)| format!("case {} => {c}\n", key(*o, c)))
                .collect::<String>()
        };
        let mut src = format!(
            "def fromOrdinal(ordinal: Int): {name} = ordinal match {{\n{}case _ => throw new NoSuchElementException(\"enum {name} has no case with ordinal: \" + ordinal)\n}}\n",
            arms(&|o, _| o.to_string())
        );
        let mut body = Vec::new();
        if all_singletons {
            src.push_str(&format!(
                "def valueOf(name: String): {name} = name match {{\n{}case _ => throw new IllegalArgumentException(\"enum {name} has no case with name: \" + name)\n}}\n",
                arms(&|_, c| format!("{c:?}"))
            ));
            let list = singletons
                .iter()
                .map(|(_, c)| c.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let mut p = Parser::new(crate::lexer::lex(&format!(
                "val values: Array[{name}] = Array({list})\n"
            ))?);
            body.push(p.statement()?);
        }
        let companion_methods = self.snippet_defs(&src)?;
        self.declare_object(
            ObjectDecl {
                name,
                is_case: false,
                parents: Vec::new(),
                body,
                super_args: Vec::new(),
                methods: companion_methods,
            },
            line,
        )
    }

    /// Parse generated source consisting only of `def`s.
    fn snippet_defs(&self, src: &str) -> Result<Vec<Func>, String> {
        let mut p = Parser::new(crate::lexer::lex(src)?);
        let mut defs = Vec::new();
        p.skip_seps();
        while !p.is(&Tok::Eof) {
            defs.push(p.parse_def()?);
            p.skip_seps();
        }
        Ok(defs)
    }

    /// An `extends P[(args)] [with T]*` clause: the supertype names in source
    /// order plus the superclass constructor arguments (empty when absent). The
    /// supertypes are recorded with their type arguments for `owner`, the type
    /// being declared (see [`Program::parent_types`]).
    fn parents_clause(&mut self, owner: &str) -> Result<(Vec<String>, Vec<Expr>), String> {
        let mut parents = Vec::new();
        let mut types = Vec::new();
        let mut super_args = Vec::new();
        if !self.is(&Tok::Extends) {
            return Ok((parents, super_args));
        }
        self.advance();
        loop {
            self.skip_seps();
            // `extends (Int => Int)` is `extends Function1[Int, Int]`.
            if self.is(&Tok::LParen) {
                let ty = self.type_ref_no_arrow()?;
                parents.push(format!("Function{}", function_arity(&ty)));
                if !matches!(self.peek(), Tok::Ident(w) if w == "with") {
                    break;
                }
                self.advance();
                continue;
            }
            let p = self.ident()?;
            if self.is(&Tok::LBracket) {
                let at = self.pos;
                match self.type_args() {
                    Ok(targs) => types.push(format!("{p}[{}]", targs.join(","))),
                    Err(_) => {
                        self.pos = at;
                        self.skip_bracket_group();
                    }
                }
            }
            // Only the first parent (the superclass) may take arguments.
            if self.is(&Tok::LParen) {
                let args = self.arg_list()?;
                if parents.is_empty() {
                    super_args = args;
                }
            }
            parents.push(p);
            // Scala 2 chains mixins with `with`; Scala 3 also accepts a comma
            // (`class AB extends A, B`).
            if matches!(self.peek(), Tok::Ident(w) if w == "with")
                || (self.is(&Tok::Comma) && matches!(self.peek_at(1), Tok::Ident(_)))
            {
                self.advance();
            } else {
                break;
            }
        }
        if !types.is_empty() {
            self.parent_types.insert(owner.to_string(), types);
        }
        Ok((parents, super_args))
    }

    /// Skip a `derives C1, C2` clause (`derives CanEqual`, `derives
    /// scala.math.Ordering`). It asks the compiler for type-class instances;
    /// the runtime has no type classes to derive them for, and whatever a
    /// derived `CanEqual` permits the reference's type checker has already
    /// accepted. Consuming exactly the clause matters: the old skip ran on to
    /// the next declaration keyword, swallowing a following `@main`.
    fn skip_derives_clause(&mut self) {
        if !matches!(self.peek(), Tok::Ident(w) if w == "derives") {
            return;
        }
        self.advance();
        loop {
            while matches!(self.peek(), Tok::Ident(_)) {
                self.advance();
                if !self.is(&Tok::Dot) {
                    break;
                }
                self.advance();
            }
            if self.is(&Tok::LBracket) {
                self.skip_bracket_group();
            }
            if !self.is(&Tok::Comma) {
                break;
            }
            self.advance();
        }
    }

    /// Skip the member modifiers that may precede a `def`/`val`/`var` inside a
    /// `class`/`trait`/`object` body. They carry no runtime meaning here (the
    /// runtime is dynamically typed and every member is reachable).
    /// Skip a member's modifiers, answering whether `lazy` was among them —
    /// the one modifier that changes what the member does.
    fn skip_member_modifiers(&mut self) -> bool {
        let mut lazy = false;
        self.skip_annotations();
        while matches!(self.peek(), Tok::Ident(w)
        if w == "override"
            || w == "private"
            || w == "protected"
            || w == "final"
            || w == "abstract"
            || w == "sealed"
            || w == "open"
            || w == "implicit"
            || w == "lazy"
            // Soft modifiers, ordinary names anywhere else.
            || (matches!(w.as_str(), "infix" | "inline" | "transparent")
                && matches!(
                    self.peek_at(1),
                    Tok::Def | Tok::Val | Tok::Case | Tok::Object | Tok::Ident(_)
                )))
        {
            lazy |= matches!(self.peek(), Tok::Ident(w) if w == "lazy");
            let access = matches!(self.peek(), Tok::Ident(w) if w == "private" || w == "protected");
            self.advance();
            // A qualified access modifier: `private[this]`, `protected[pkg]`.
            if access && self.is(&Tok::LBracket) {
                self.skip_bracket_group();
            }
            self.skip_annotations();
        }
        lazy
    }

    /// Skip the annotations heading a member or a block statement: `@tailrec`,
    /// `@inline`, `@deprecated("gone", "3.0")`, `@annotation.tailrec`. None of
    /// them changes what a program prints — `@tailrec` only asks the compiler
    /// to REJECT a method that is not tail recursive, and a program the
    /// reference accepts already is one — so each is consumed with its
    /// qualified name, optional type arguments and argument lists. Only an `@`
    /// followed by an identifier is an annotation; the pattern binder
    /// `n @ Some(v)` never starts a member or a statement.
    fn skip_annotations(&mut self) {
        while self.is(&Tok::At) && matches!(self.peek_at(1), Tok::Ident(_)) {
            self.advance();
            self.advance();
            while self.is(&Tok::Dot) && matches!(self.peek_at(1), Tok::Ident(_)) {
                self.advance();
                self.advance();
            }
            if self.is(&Tok::LBracket) {
                self.skip_bracket_group();
            }
            while self.is(&Tok::LParen) {
                self.skip_paren_group();
            }
            self.skip_seps();
        }
    }

    /// Consume a `( … )` group, balancing nested parentheses. The cursor is on
    /// `(` — an annotation's argument list (`@deprecated("gone", "3.0")`).
    fn skip_paren_group(&mut self) {
        let mut depth = 0;
        loop {
            match self.advance() {
                Tok::LParen => depth += 1,
                Tok::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Eof => break,
                _ => {}
            }
        }
    }

    /// Consume a `[ … ]` group, balancing nested brackets. The cursor is on `[`.
    /// Whether a bare `Using` names `scala.util.Using`: imported by name, or
    /// under a `scala.util._` wildcard.
    fn using_in_scope(&self) -> bool {
        self.imports
            .get("Using")
            .is_some_and(|p| p.join(".") == "scala.util.Using")
            || self.wildcards.iter().any(|w| w.join(".") == "scala.util")
    }

    /// A `[T, U]` type-argument list (cursor on `[`), as the types written.
    fn type_args(&mut self) -> Result<Vec<String>, String> {
        self.eat(&Tok::LBracket)?;
        let mut targs = vec![self.type_ref()?];
        while self.is(&Tok::Comma) {
            self.advance();
            targs.push(self.type_ref()?);
        }
        self.eat(&Tok::RBracket)?;
        Ok(targs)
    }

    /// The type arguments of a call whose callee the parser does not type, when
    /// they type its arguments (see [`is_numeric`]); any others are passed over.
    fn numeric_type_args(&mut self) -> Vec<String> {
        let at = self.pos;
        match self.type_args() {
            Ok(targs) if targs.iter().any(|t| is_numeric(t)) => targs,
            _ => {
                self.pos = at;
                self.skip_bracket_group();
                Vec::new()
            }
        }
    }

    /// `call` with the argument clauses after its first that the `def` `name`
    /// declares: `f[Long](1)(g)` applies the type arguments to both.
    fn further_clauses(&mut self, mut call: Expr, name: &str) -> Result<Expr, String> {
        let declared = self.def_clauses.get(name);
        let count = declared.and_then(|n| n.iter().max().copied()).unwrap_or(1);
        for _ in 1..count {
            let clause = if self.is(&Tok::LParen) {
                self.arg_list()?
            } else if self.is(&Tok::LBrace) {
                vec![self.brace_arg()?]
            } else {
                break;
            };
            if let Expr::Call { args, .. } = &mut call {
                args.extend(clause);
            }
        }
        Ok(call)
    }

    fn skip_bracket_group(&mut self) {
        let mut depth = 0;
        loop {
            match self.advance() {
                Tok::LBracket => depth += 1,
                Tok::RBracket => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                Tok::Eof => break,
                _ => {}
            }
        }
    }

    /// Parse a non-`main` `def name[(...)]: T = body` into a [`Func`]. The cursor
    /// is on `def`. Type parameters and parameter/return types are consumed but
    /// only parameter *names* are kept (the runtime is dynamically typed).
    /// The `[…]` clause of a `def`: its type-parameter names, and the context
    /// bounds written on them.
    ///
    /// `[A]` answers `(["A"], [])`; `[A: Sh]` answers `(["A"], [Sh[A]])`, which
    /// the caller turns into a `using` parameter of that type.
    fn type_param_clause(&mut self) -> Result<TypeParams, String> {
        let mut names = Vec::new();
        let mut bounds = Vec::new();
        if !self.is(&Tok::LBracket) {
            return Ok((names, bounds));
        }
        self.advance();
        while !self.is(&Tok::RBracket) && !self.is(&Tok::Eof) {
            self.skip_annotations();
            // A variance mark or a comma between parameters.
            let Tok::Ident(name) = self.advance() else {
                continue;
            };
            // `F[_]` — the parameter's own parameters.
            if self.is(&Tok::LBracket) {
                self.skip_bracket_group();
            }
            while matches!(self.peek(), Tok::Lt | Tok::Gt) {
                self.advance();
                self.eat(&Tok::Colon)?;
                self.type_ref()?;
            }
            // `A: Show`, `A: Show : Eq`, `A: {Show, Eq as e}`.
            while self.is(&Tok::Colon) {
                self.advance();
                let braced = self.is(&Tok::LBrace);
                loop {
                    if braced {
                        self.advance();
                        self.skip_seps();
                    }
                    bounds.push(self.context_bound(&name)?);
                    self.skip_seps();
                    if !braced || !self.is(&Tok::Comma) {
                        break;
                    }
                }
                if braced {
                    self.eat(&Tok::RBrace)?;
                }
            }
            names.push(name);
        }
        self.eat(&Tok::RBracket)?;
        for n in &names {
            self.type_aliases.remove(n);
        }
        Ok((names, bounds))
    }

    /// One context bound of the type parameter `tparam`: `Show`, or the named
    /// `Show as s`.
    fn context_bound(&mut self, tparam: &str) -> Result<ContextBound, String> {
        let bound = self.type_ref_stop_with()?;
        let named = matches!(self.peek(), Tok::Ident(w) if w == "as");
        if named {
            self.advance();
        }
        Ok(ContextBound {
            name: named.then(|| self.ident()).transpose()?,
            ty: format!("{bound}[{tparam}]"),
        })
    }

    fn parse_def(&mut self) -> Result<Func, String> {
        // A type parameter or a member alias declared inside the def is scoped to it.
        let outer_aliases = self.type_aliases.clone();
        let def = self.parse_def_inner();
        self.type_aliases = outer_aliases;
        def
    }

    fn parse_def_inner(&mut self) -> Result<Func, String> {
        self.eat(&Tok::Def)?;
        // A symbolic name — `def +(o: Pt)`, `def ++(o: V)`, `def <(o: Pt)` — is
        // an ordinary method; the infix use `a + b` reaches it through the
        // compiler's user-operator dispatch.
        let name = match def_operator(self.peek()) {
            Some(op) => {
                self.advance();
                op
            }
            None => match self.peek().clone() {
                Tok::Op(op) => {
                    self.advance();
                    op
                }
                _ => self.ident()?,
            },
        };
        // `[T, U]` / `[A: Ord]` — the type-parameter clause. The NAMES are kept
        // (implicit resolution substitutes them at a call site) and so are the
        // CONTEXT BOUNDS, which are a `using` parameter in disguise: `[A: Sh]`
        // declares an unnamed `using` parameter of type `Sh[A]`.
        let (type_params, bounds) = self.type_param_clause()?;
        // Parameter list. Scala allows a parameterless `def name = …`, so the
        // `(` is optional.
        let (mut params, mut sig) = self.param_list()?;
        // Optional `: ReturnType`.
        let mut ret_ty = None;
        if self.is(&Tok::Colon) {
            self.advance();
            ret_ty = Some(self.type_ref()?);
        }
        // `def f(x: A): Ctx ?=> B` is `def f(x: A)(using Ctx): B`.
        let mut contextual = None;
        if let Some((types, result)) = ret_ty.as_deref().and_then(context_function) {
            let names: Vec<String> = (0..types.len())
                .map(|i| format!("using${}", params.len() + i))
                .collect();
            for (i, ty) in types.into_iter().enumerate() {
                params.push(names[i].clone());
                sig.push(ParamSig {
                    ty: Some(ty),
                    implicit_clause: true,
                    clause_start: i == 0,
                    ..ParamSig::default()
                });
            }
            contextual = Some(names);
            ret_ty = Some(result.to_string());
        }
        // A context bound is a `using` parameter with no name of its own, so
        // one is synthesized. It goes LAST, after every written clause, which
        // is where Scala puts it.
        for (i, bound) in bounds.into_iter().enumerate() {
            params.push(bound.name.unwrap_or_else(|| format!("evidence${}", i + 1)));
            sig.push(ParamSig {
                ty: Some(bound.ty),
                implicit_clause: true,
                clause_start: i == 0,
                ..ParamSig::default()
            });
        }
        // No `= body` — an abstract declaration (`def area: Double` in a trait).
        if !self.is(&Tok::Assign) {
            return Ok(Func {
                name,
                params,
                sig,
                type_params,
                ret_ty,
                captured: 0,
                body: Vec::new(),
                is_abstract: true,
            });
        }
        self.eat(&Tok::Assign)?;
        self.skip_seps();
        let body = if self.is(&Tok::LBrace) {
            self.advance();
            self.block()?
        } else {
            vec![self.statement()?]
        };
        let body = match (contextual, body.as_slice()) {
            // `= c ?=> e` names the synthesized parameters.
            (
                Some(names),
                [Stmt {
                    kind: StmtKind::Expr(Expr::Call { name, args, line }),
                    ..
                }],
            ) if name == CONTEXT_LITERAL => vec![Stmt {
                line: *line,
                kind: StmtKind::Expr(Expr::Method {
                    recv: Box::new(args[0].clone()),
                    name: "apply".to_string(),
                    args: names.into_iter().map(Expr::Var).collect(),
                    line: *line,
                }),
            }],
            _ => body,
        };
        Ok(Func {
            name,
            params,
            sig,
            type_params,
            ret_ty,
            captured: 0,
            body,
            is_abstract: false,
        })
    }

    /// Parse a `def`'s parameter list, returning the names and their
    /// [`ParamSig`]s. The `(` is optional — Scala allows a parameterless
    /// `def name = …`. A second parameter list (currying) is parsed and its
    /// parameters appended, which is exact for a call written with both lists
    /// supplied.
    fn param_list(&mut self) -> Result<(Vec<String>, Vec<ParamSig>), String> {
        let mut params = Vec::new();
        let mut sig = Vec::new();
        let mut clause = 0usize;
        while self.is(&Tok::LParen) {
            self.advance();
            self.skip_seps();
            // The first parameter of every clause AFTER the first carries the
            // boundary — see [`ParamSig::clause_start`].
            let mut first_of_clause = clause > 0;
            clause += 1;
            // `implicit`/`using` lead a parameter LIST, so the marker applies to
            // every parameter in this clause.
            let mut implicit_clause = false;
            while !self.is(&Tok::RParen) && !self.is(&Tok::Eof) {
                // `implicit`/`using` lead a parameter list, not a parameter.
                if matches!(self.peek(), Tok::Ident(w) if w == "implicit" || w == "using")
                    && !matches!(
                        self.toks.get(self.pos + 1).map(|t| &t.kind),
                        Some(Tok::Colon)
                    )
                {
                    implicit_clause = true;
                    self.advance();
                    self.skip_seps();
                    continue;
                }
                // `val`/`var` prefixes are legal on a class parameter.
                if self.is(&Tok::Val) || self.is(&Tok::Var) {
                    self.advance();
                }
                // An anonymous context parameter — `(using Show[A])` names only
                // the type; the body reaches it through `summon`. It is bound
                // under a name no source identifier can spell.
                if implicit_clause && !matches!(self.peek_at(1), Tok::Colon) {
                    let ty = self.type_ref()?;
                    params.push(format!("using${}", params.len()));
                    sig.push(ParamSig {
                        ty: Some(ty),
                        clause_start: first_of_clause,
                        implicit_clause,
                        ..ParamSig::default()
                    });
                    first_of_clause = false;
                    if self.is(&Tok::Comma) {
                        self.advance();
                        self.skip_seps();
                        continue;
                    }
                    break;
                }
                // `inline x: Int` — an inline parameter of an `inline def`. It
                // asks the compiler to substitute the argument expression rather
                // than bind its value; the argument is still evaluated where the
                // body reads it, which for the pure arguments the reference
                // accepts prints the same.
                if matches!(self.peek(), Tok::Ident(w) if w == "inline")
                    && matches!(self.peek_at(1), Tok::Ident(_))
                    && matches!(self.peek_at(2), Tok::Colon)
                {
                    self.advance();
                }
                let pname = self.ident()?;
                let mut ps = ParamSig::default();
                if self.is(&Tok::Colon) {
                    self.advance();
                    // `x: => Int` — a by-name parameter. `type_ref` folds the
                    // arrow into the type string, so the leading `=>` is the
                    // marker.
                    // A context function parameter (`body: Ctx ?=> T`) is a thunk
                    // as well, one taking the givens its argument reads.
                    ps.by_name = self.is(&Tok::FatArrow);
                    let ty = self.type_ref()?;
                    ps.by_name |= context_function(&ty).is_some();
                    ps.ty = Some(ty);
                    // `xs: Int*` — a repeated parameter.
                    if self.is(&Tok::Star) {
                        self.advance();
                        ps.vararg = true;
                    }
                }
                // `b: Int = 10` — a default argument.
                if self.is(&Tok::Assign) {
                    self.advance();
                    self.skip_seps();
                    ps.default = Some(self.expression()?);
                }
                ps.clause_start = first_of_clause;
                ps.implicit_clause = implicit_clause;
                first_of_clause = false;
                params.push(pname);
                sig.push(ps);
                if self.is(&Tok::Comma) {
                    self.advance();
                    self.skip_seps();
                } else {
                    break;
                }
            }
            self.eat(&Tok::RParen)?;
        }
        Ok((params, sig))
    }

    /// If the cursor is at `def main(…) [: Type] = <body>`, parse the body and
    /// return it. Otherwise leave the cursor untouched and return None.
    fn try_main(&mut self) -> Result<Option<Vec<Stmt>>, String> {
        if !self.is(&Tok::Def) {
            return Ok(None);
        }
        let save = self.pos;
        self.advance(); // def
        if !matches!(self.peek(), Tok::Ident(n) if n == "main") {
            self.pos = save;
            return Ok(None);
        }
        self.advance(); // main
        if !self.is(&Tok::LParen) {
            self.pos = save;
            return Ok(None);
        }
        self.eat(&Tok::LParen)?;
        // The parameter list. Only its NAME is kept: whatever `main` calls its
        // `Array[String]` parameter, the value is the program's arguments.
        let argv_name = match self.peek() {
            Tok::Ident(n) => Some(n.clone()),
            _ => None,
        };
        let mut depth = 1;
        while depth > 0 && !self.is(&Tok::Eof) {
            match self.advance() {
                Tok::LParen => depth += 1,
                Tok::RParen => depth -= 1,
                _ => {}
            }
        }
        // optional `: ReturnType`
        if self.is(&Tok::Colon) {
            self.advance();
            while !self.is(&Tok::Assign) && !self.is(&Tok::LBrace) && !self.is(&Tok::Eof) {
                self.advance();
            }
        }
        // `= <body>` — a method body is `= { block }` or `= singleExpr`.
        self.eat(&Tok::Assign)?;
        self.skip_seps();
        let line = self.line();
        let mut body = if self.is(&Tok::LBrace) {
            self.advance();
            self.block()?
        } else {
            vec![self.statement()?]
        };
        // Bind the parameter, so `args.length` and `args.mkString(",")` read the
        // command line rather than dereferencing `null`. Scala's `extends App`
        // form is deliberately NOT given the same treatment: there `args` is a
        // method on the object that the `DelayedInit` body runs ahead of, so the
        // reference really is null and the reference throws
        // `NullPointerException` (verified on Scala 3.8.4 / JDK 26.0.2).
        if let Some(name) = argv_name {
            body.insert(
                0,
                Stmt {
                    kind: StmtKind::Local {
                        name,
                        ty: Some("Array[String]".to_string()),
                        init: Some(Expr::MainArgv),
                        is_val: true,
                        is_lazy: false,
                    },
                    line,
                },
            );
        }
        Ok(Some(body))
    }

    /// Skip a non-`main` member: a brace-delimited body, or up to the next
    /// statement separator at bracket depth 0.
    fn skip_member(&mut self) -> Result<(), String> {
        let mut pdepth = 0i32;
        while !self.is(&Tok::Eof) {
            match self.peek() {
                Tok::LBrace if pdepth == 0 => {
                    let mut depth = 0;
                    loop {
                        match self.advance() {
                            Tok::LBrace => depth += 1,
                            Tok::RBrace => {
                                depth -= 1;
                                if depth == 0 {
                                    return Ok(());
                                }
                            }
                            Tok::Eof => return Ok(()),
                            _ => {}
                        }
                    }
                }
                Tok::Newline | Tok::Semi if pdepth == 0 => {
                    self.advance();
                    return Ok(());
                }
                Tok::RBrace if pdepth == 0 => return Ok(()),
                Tok::LParen | Tok::LBracket => {
                    pdepth += 1;
                    self.advance();
                }
                Tok::RParen | Tok::RBracket => {
                    pdepth -= 1;
                    self.advance();
                }
                _ => {
                    self.advance();
                }
            }
        }
        Ok(())
    }

    /// Parse a `{ ... }` body already past the opening brace; consumes the `}`.
    /// A nested `def` stays *in place* as a [`StmtKind::DefDecl`] so the
    /// [`crate::resolve`] pass can see which block declared it; that pass hoists
    /// it (uniquely renamed, with its captures lambda-lifted into parameters)
    /// into the flat function namespace the compiler consumes.
    ///
    /// A nested TYPE is not a statement and does not stay in place: Scala lets a
    /// `class`/`trait`/`object` be declared wherever a statement can appear, and
    /// the entry object's body — the whole program, under `extends App` — is the
    /// commonest such place. It is filed straight into the declaration lists
    /// [`Parser::program`] fills, so `object T extends App { class C(…); … }`
    /// declares exactly what `class C(…)` beside the object would.
    fn block(&mut self) -> Result<Vec<Stmt>, String> {
        let outer_aliases = self.type_aliases.clone();
        let outer_givens = std::mem::take(&mut self.fresh_givens);
        let mut out = Vec::new();
        self.skip_seps();
        while !self.is(&Tok::RBrace) && !self.is(&Tok::Eof) {
            self.skip_annotations();
            let (first, line) = (self.declared.len(), self.line());
            let at = out.len();
            let alias = matches!(self.peek(), Tok::Ident(w) if w == "given");
            // A block-local `enum` joins the flat type namespace exactly as a
            // block-local `case class` does.
            if self.at_enum_start() {
                self.enum_decl()?;
            } else if self.at_nested_declaration() {
                self.nested_declaration()?;
            } else {
                out.push(self.statement()?);
            }
            // Leave a mark where each type was declared (see `crate::scoping`).
            let types = self.declared.split_off(first);
            if !types.is_empty() {
                self.local_types.extend(types.iter().cloned());
                let mark = Stmt {
                    line,
                    kind: StmtKind::TypeDecl(types),
                };
                out.insert(at, mark);
            }
            // An alias given is initialized at its first use.
            if let Some(Stmt {
                kind:
                    StmtKind::Local {
                        is_lazy,
                        init: Some(init),
                        ..
                    },
                ..
            }) = out.last_mut().filter(|_| alias)
            {
                *is_lazy = !matches!(
                    init,
                    Expr::Int(_) | Expr::Str(_) | Expr::Bool(_) | Expr::Lambda { .. }
                );
            }
            for (name, ty) in std::mem::take(&mut self.fresh_givens) {
                self.block_givens.insert(name.clone());
                out.push(given_mark(name, ty, false));
            }
            self.skip_seps();
        }
        self.eat(&Tok::RBrace)?;
        self.fresh_givens = outer_givens;
        self.type_aliases = outer_aliases;
        Ok(out)
    }

    /// Whether the cursor is on a type declaration in STATEMENT position.
    ///
    /// Stricter than [`Parser::at_declaration_start`], which also fires on a
    /// bare `case`: inside a block a bare `case` is a `match` arm, so `case` is
    /// only a declaration when `class`/`object` follows it. Neither of those two
    /// words can be an identifier — both are reserved — so no expression
    /// statement can be mistaken for a declaration here.
    /// Whether the cursor is on an `enum` declaration: the soft keyword and a
    /// name.
    fn at_enum_start(&self) -> bool {
        matches!(self.peek(), Tok::Ident(w) if w == "enum")
            && matches!(self.peek_at(1), Tok::Ident(_))
    }

    fn at_nested_declaration(&self) -> bool {
        if self.is(&Tok::Object) {
            return true;
        }
        if matches!(self.peek(), Tok::Ident(w) if w == "class" || w == "trait") {
            return true;
        }
        if !self.is(&Tok::Case) {
            return false;
        }
        match self.toks.get(self.pos + 1).map(|t| &t.kind) {
            Some(Tok::Object) => true,
            Some(Tok::Ident(w)) => w == "class",
            _ => false,
        }
    }

    /// Consume a type declaration met in statement position and file it in the
    /// flat namespace the compiler consumes.
    ///
    /// A nested `object` that would itself be an entry point (it `extends App`
    /// or declares `def main`) is REFUSED rather than silently demoted: its body
    /// would otherwise be dropped, which is a wrong answer where this is a
    /// diagnosable one.
    fn nested_declaration(&mut self) -> Result<(), String> {
        let line = self.line();
        let is_case = if self.is(&Tok::Case) {
            self.advance();
            true
        } else {
            false
        };
        if self.is(&Tok::Object) {
            match self.object_decl(is_case)? {
                TopObject::Singleton(o) => self.declare_object(o, line)?,
                TopObject::Entry(name, _) => {
                    return Err(format!(
                        "scalars: nested entry object `{name}` (`extends App` / `def main`) on line {line}"
                    ))
                }
            }
        } else {
            let is_trait = matches!(self.peek(), Tok::Ident(w) if w == "trait");
            let c = self.class_decl(is_case, is_trait)?;
            self.declare_class(c, line)?;
        }
        Ok(())
    }

    /// Record the enclosing-type chain of a declared type (see
    /// [`Program::jvm_prefixes`]).
    fn note_jvm_prefix(&mut self, name: &str) {
        if !self.type_path.is_empty() {
            let prefix = format!("{}$", self.type_path.join("$"));
            self.jvm_prefixes.insert(name.to_string(), prefix);
        }
    }

    /// File a `class`/`trait` declaration, refusing a name already declared.
    ///
    /// Scala distinguishes same-named types by SCOPE: `def a() = { case class
    /// Q(v: Int); … }` and `def b() = { case class Q(v: Int, w: Int); … }`
    /// declare two different `Q`s, and a member `class Q` shadows a top-level
    /// one. Every declaration here lands in ONE flat namespace, so a second `Q`
    /// would silently replace the first and every mention of `Q` in the program
    /// would resolve to whichever won — a wrong answer, and a quiet one. Refuse
    /// instead: a program that cannot be modelled must not be run.
    ///
    /// A `class Q` beside an `object Q` is the COMPANION idiom, which Scala
    /// allows and this frontend supports, so the two kinds are counted apart.
    fn declare_class(&mut self, c: ClassDecl, line: u32) -> Result<(), String> {
        if self.classes.iter().any(|d| d.name == c.name) {
            return Err(format!(
                "scalars: type `{}` is already declared; shadowing type declarations are not modelled (line {line})",
                c.name
            ));
        }
        self.note_jvm_prefix(&c.name);
        if !c.name.starts_with("$anon") {
            self.declared.push(c.name.clone());
        }
        self.classes.push(c);
        Ok(())
    }

    /// File a singleton `object` declaration. The companion-aware counterpart of
    /// [`Parser::declare_class`], and refusing a redeclaration for the same
    /// reason: one flat namespace cannot hold two.
    fn declare_object(&mut self, o: ObjectDecl, line: u32) -> Result<(), String> {
        // An `enum`'s companion is synthesized (see `enum_decl`), and a
        // program's own `object` of the same name adds members to that one
        // companion, whichever comes first in the source.
        if self.enums.contains_key(&o.name) {
            if let Some(d) = self.objects.iter_mut().find(|d| d.name == o.name) {
                d.parents.extend(o.parents);
                d.body.extend(o.body);
                d.methods.extend(o.methods);
                return Ok(());
            }
        }
        if self.objects.iter().any(|d| d.name == o.name) {
            return Err(format!(
                "scalars: object `{}` is already declared; shadowing object declarations are not modelled (line {line})",
                o.name
            ));
        }
        self.note_jvm_prefix(&o.name);
        self.declared.push(o.name.clone());
        self.objects.push(o);
        Ok(())
    }

    /// Parse a `{ ... }` or a single statement into a statement list. Leading
    /// separators (a line break after the header) are tolerated.
    fn braced_or_single(&mut self) -> Result<Vec<Stmt>, String> {
        self.skip_seps();
        if self.is(&Tok::LBrace) {
            self.advance();
            self.block()
        } else {
            Ok(vec![self.statement()?])
        }
    }

    /// Parse one statement, tagging it with the source line of its first token
    /// (the single choke point every statement — top-level or nested — flows
    /// through, so `--dap` markers land on real lines).
    /// Consume a `package`/`import`/`export` clause, cursor on the keyword.
    ///
    /// It runs to the end of the line — or to the first token that can only
    /// start a declaration, because newline inference emits no separator before
    /// `case`, so an `import …` line followed by a `case class` would otherwise
    /// swallow the declaration whole.
    ///
    /// Shared by the top-level prologue and the block-statement form so the two
    /// cannot disagree about where a clause ends.
    /// A `{a, b => c}` selector list is skipped whole, so the `}` that CLOSES it
    /// does not read as the end of the enclosing block. Only a `}` at depth zero
    /// stops the clause, which is what makes a block-local
    /// `import scala.util.{Try, Success}` end at the right token.
    fn skip_import_clause(&mut self) {
        // An `export` outside a class or object body forwards to members that
        // are in this same file, which an import of them reaches as well.
        let importing = matches!(self.peek(), Tok::Ident(w) if w == "import" || w == "export");
        self.advance(); // package/import/export
        let mut start = self.pos;
        let mut depth = 0u32;
        loop {
            match self.peek() {
                Tok::LBrace => depth += 1,
                Tok::RBrace if depth == 0 => break,
                Tok::RBrace => depth -= 1,
                Tok::Newline | Tok::Semi | Tok::Eof if depth == 0 => break,
                // `import a.b, c.d` is two import clauses; `c.d` may be
                // relative to the first (`import scala.util.boundary,
                // boundary.break`).
                Tok::Comma if depth == 0 && importing => {
                    self.record_import(start, self.pos);
                    start = self.pos + 1;
                }
                _ if depth == 0 && self.at_declaration_start() => break,
                _ => {}
            }
            self.advance();
        }
        if importing {
            self.record_import(start, self.pos);
        }
    }

    /// Whether an `import` brings `scala.collection.immutable.Queue` into scope
    /// as `Queue` — by its own selector or by a wildcard over the package.
    fn immutable_queue_imported(&self) -> bool {
        let immutable = |p: &[String]| {
            matches!(
                p.iter().map(String::as_str).collect::<Vec<_>>().as_slice(),
                ["immutable"] | ["collection", "immutable"] | ["scala", "collection", "immutable"]
            )
        };
        match self.imports.get("Queue") {
            Some(path) => path
                .split_last()
                .is_some_and(|(member, prefix)| member == "Queue" && immutable(prefix)),
            None => self.wildcards.iter().any(|w| immutable(w)),
        }
    }

    /// The collection constructor a bare `name` selects when an `import` bound
    /// it to a `scala.collection.mutable` factory, else `None`.
    ///
    /// Only the names whose meaning the import CHANGES need this: `ListBuffer`
    /// and the rest already resolve to the mutable factory unqualified, because
    /// nothing else in scope answers to them. `Set` and `Map` do, and the
    /// import is what says which one is meant.
    fn imported_mutable_ctor(&self, name: &str) -> Option<String> {
        let member = match self.imports.get(name) {
            Some(path) => {
                let (member, prefix) = path.split_last()?;
                if !is_mutable_path(prefix) {
                    return None;
                }
                member.clone()
            }
            // A wildcard over the mutable package names every factory in it,
            // so `import scala.collection.mutable._` makes a bare `Set(1, 2)`
            // the mutable one exactly as the selector import does.
            None if self.wildcards.iter().any(|w| is_mutable_path(w)) => name.to_string(),
            None => return None,
        };
        let member = &member;
        Some(match member.as_str() {
            "Set" | "HashSet" => "mutable.Set".to_string(),
            "Map" | "HashMap" => "mutable.Map".to_string(),
            other => mutable_buffer_ctor(other)?.to_string(),
        })
    }

    /// Record what an `import` clause's NAMED selectors bind, from the token
    /// range the skip above consumed.
    ///
    /// The clause is `import a.b.c`, `import a.b.{x, y => z}`, or
    /// `import a.b._`. Only the first two contribute: each selector maps the
    /// local name a program may then write bare to the qualified path it stands
    /// for. A wildcard names nothing, so it records nothing.
    ///
    /// Read off the tokens rather than parsed into a clause type because an
    /// import has no runtime meaning here beyond this mapping — see
    /// [`Program::imports`].
    /// Whether the bare name `local` was imported as a path ending in `tail`
    /// — `import scala.util.boundary.break` and the relative
    /// `import scala.util.boundary, boundary.break` both end in
    /// `boundary.break`.
    fn import_names(&self, local: &str, tail: &[&str]) -> bool {
        self.imports
            .get(local)
            .is_some_and(|p| p.len() >= tail.len() && p[p.len() - tail.len()..] == *tail)
    }

    /// Whether `boundary` names `scala.util.boundary` — imported by name, or
    /// opened by `import scala.util._`.
    fn boundary_imported(&self) -> bool {
        self.import_names("boundary", &["util", "boundary"])
            || self.wildcards.iter().any(|w| w == &["scala", "util"])
    }

    /// How many tokens of a qualified `scala.util.` / `util.` prefix stand
    /// before a `boundary` identifier at the cursor — 4 for
    /// `scala . util . boundary`, 2 for `util . boundary` — or `None` when the
    /// cursor does not start such a path.
    fn qualified_boundary_prefix(&self) -> Option<usize> {
        let ident = |n: usize, w: &str| matches!(self.peek_at(n), Tok::Ident(s) if s == w);
        let dot = |n: usize| matches!(self.peek_at(n), Tok::Dot);
        if ident(0, "scala") && dot(1) && ident(2, "util") && dot(3) && ident(4, "boundary") {
            return Some(4);
        }
        if ident(0, "util") && dot(1) && ident(2, "boundary") {
            return Some(2);
        }
        None
    }

    /// Whether a `boundary` at the cursor opens a block: `boundary { … }`,
    /// `boundary[T] { … }` or `boundary(e)`.
    fn at_boundary_block(&self, at: usize) -> bool {
        matches!(
            self.peek_at(at + 1),
            Tok::LBrace | Tok::LBracket | Tok::LParen
        )
    }

    /// `boundary { body }` — Scala 3's `scala.util.boundary`. The library
    /// implements it with an exception: the block's `Label` is a fresh object,
    /// `break(v)` throws a `boundary.Break(label, v)`, and `boundary` catches
    /// a `Break` whose label is its own and answers its value. That is exactly
    /// the desugar here:
    ///
    /// `{ val l: Label[T] = new Object; try { body } catch { case b: Break if
    /// b.label == l => b.value } }`
    ///
    /// The label is a given of that block, so a `using
    /// Label[T]` clause finds it. Label and value ride in the throwable's
    /// `cause` slot as a pair, so a `Break` that is not this block's own fails
    /// the guard and keeps unwinding. Because `Break` is a `RuntimeException`,
    /// an intervening `catch { case e: Exception }` catches it, and a `finally`
    /// on the way out runs — both as in Scala.
    fn boundary_block(&mut self) -> Result<Expr, String> {
        let line = self.line();
        self.advance(); // boundary
        let ty = if self.is(&Tok::LBracket) {
            self.advance();
            let ty = self.type_ref()?;
            self.eat(&Tok::RBracket)?;
            format!("Label[{ty}]")
        } else {
            "Label".to_string()
        };
        self.boundary_seq += 1;
        let label = format!("$label{}", self.boundary_seq);
        let caught = format!("$break{}", self.boundary_seq);
        let body = if self.is(&Tok::LParen) {
            self.arg_list().map(|mut args| args.pop())
        } else {
            self.brace_arg().map(Some)
        };
        let body = match body? {
            // `boundary { l ?=> … }` names the label.
            Some(Expr::Call { name, mut args, .. }) if name == CONTEXT_LITERAL => Expr::Method {
                recv: Box::new(args.remove(0)),
                name: "apply".to_string(),
                args: vec![Expr::Var(label.clone())],
                line,
            },
            Some(e) => e,
            None => Expr::Tuple(Vec::new()),
        };
        let statement = |kind: StmtKind| Stmt { line, kind };
        let body = match body {
            Expr::Block(stmts) => stmts,
            e => vec![statement(StmtKind::Expr(e))],
        };
        let payload = |field: &str| Expr::Method {
            recv: Box::new(Expr::Method {
                recv: Box::new(Expr::Var(caught.clone())),
                name: "getCause".to_string(),
                args: Vec::new(),
                line: 0,
            }),
            name: field.to_string(),
            args: Vec::new(),
            line: 0,
        };
        let guard = Expr::Binary {
            op: BinOp::Eq,
            lhs: Box::new(payload("_1")),
            rhs: Box::new(Expr::Var(label.clone())),
        };
        Ok(Expr::Block(vec![
            statement(StmtKind::Local {
                name: label.clone(),
                ty: Some(ty.clone()),
                init: Some(Expr::New {
                    name: "Object".to_string(),
                    args: Vec::new(),
                    line,
                }),
                is_val: true,
                is_lazy: false,
            }),
            given_mark(label, ty, false),
            statement(StmtKind::Expr(Expr::Try {
                body,
                catches: vec![MatchArm {
                    pat: Pattern::Typed {
                        name: caught.clone(),
                        ty: BOUNDARY_BREAK.to_string(),
                    },
                    guard: Some(guard),
                    body: vec![Stmt {
                        line: 0,
                        kind: StmtKind::Expr(payload("_2")),
                    }],
                }],
                finalizer: None,
            })),
        ]))
    }

    /// `break(v)` / `break()` / `break` at the `break` token: throw the `Break`
    /// of the innermost given `Label` (see [`BOUNDARY_LABEL`]), or of the one
    /// passed in `break(v)(using l)`, carrying `v` (`()` when absent).
    fn boundary_break(&mut self) -> Result<Expr, String> {
        let line = self.line();
        self.advance(); // break
        let mut args = Vec::new();
        let mut explicit = None;
        while self.is(&Tok::LParen) {
            if matches!(self.peek_at(1), Tok::Ident(w) if w == "using") {
                explicit = self.arg_list()?.pop();
                break;
            }
            if !args.is_empty() {
                break;
            }
            args = self.arg_list()?;
        }
        if args.len() > 1 {
            return Err(format!(
                "scalars: `break` takes at most one argument, found {} on line {line}",
                args.len()
            ));
        }
        let value = args.pop().unwrap_or(Expr::Tuple(Vec::new()));
        // The value's type tells nested labels apart.
        let typed = matches!(
            value,
            Expr::Int(_) | Expr::Str(_) | Expr::Bool(_) | Expr::Var(_)
        );
        let label = explicit.unwrap_or_else(|| Expr::Call {
            name: BOUNDARY_LABEL.to_string(),
            args: typed.then(|| value.clone()).into_iter().collect(),
            line,
        });
        Ok(Expr::Throw {
            value: Box::new(Expr::New {
                name: BOUNDARY_BREAK.to_string(),
                args: vec![Expr::Null, Expr::Tuple(vec![label, value])],
                line,
            }),
            line,
        })
    }

    /// Whether the cursor is on an `export` clause.
    fn at_export(&self) -> bool {
        matches!(self.peek(), Tok::Ident(w) if w == "export")
    }

    /// An `export` clause in the body of `owner` (see [`crate::export`]).
    fn export_clause(&mut self, owner: &str, in_object: bool) -> Result<(), String> {
        let line = self.line();
        self.advance();
        loop {
            let mut path = vec![self.ident()?];
            let mut selectors = Vec::new();
            while self.is(&Tok::Dot) {
                self.advance();
                match self.peek() {
                    Tok::Star => {
                        self.advance();
                        selectors.push(Selector::Wildcard);
                    }
                    Tok::LBrace => {
                        self.advance();
                        while !self.is(&Tok::RBrace) {
                            self.skip_seps();
                            selectors.push(if self.is(&Tok::Star) {
                                self.advance();
                                Selector::Wildcard
                            } else {
                                let name = self.ident()?;
                                self.export_selector(name)?
                            });
                            self.skip_seps();
                            if self.is(&Tok::Comma) {
                                self.advance();
                            }
                        }
                        self.advance();
                    }
                    _ => path.push(self.ident()?),
                }
            }
            if selectors.is_empty() {
                let name = path.pop().unwrap_or_default();
                selectors.push(self.export_selector(name)?);
            }
            self.exports.push(Export {
                owner: owner.to_string(),
                in_object,
                path,
                selectors,
                line,
            });
            if !self.is(&Tok::Comma) {
                return Ok(());
            }
            self.advance();
        }
    }

    /// Read the clauses of the entry object as imports: its members are the
    /// unit's own names, so there is no instance to forward from.
    fn import_exports(&mut self, entry: &str) {
        let (own, rest) = std::mem::take(&mut self.exports)
            .into_iter()
            .partition(|e| e.in_object && e.owner == entry);
        self.exports = rest;
        let own: Vec<Export> = own;
        for export in own {
            for selector in export.selectors {
                let mut path = export.path.clone();
                match selector {
                    Selector::Wildcard => self.wildcards.push(path),
                    Selector::Named(_, alias) if alias == "_" => {}
                    Selector::Named(name, alias) => {
                        path.push(name);
                        self.imports.insert(alias, path);
                    }
                }
            }
        }
    }

    /// The selector of the member `name`, with its `as alias` when written.
    fn export_selector(&mut self, name: String) -> Result<Selector, String> {
        if !matches!(self.peek(), Tok::Ident(w) if w == "as") {
            return Ok(Selector::Named(name.clone(), name));
        }
        self.advance();
        Ok(Selector::Named(name, self.ident()?))
    }

    fn record_import(&mut self, start: usize, end: usize) {
        let mut path: Vec<String> = Vec::new();
        let mut i = start;
        while i < end {
            match &self.toks[i].kind {
                Tok::Ident(w) => path.push(w.clone()),
                // Scala 3 spells the wildcard `*` (`import a.b.*`); Scala 2's
                // `_` is the marker the rest of this function reads.
                Tok::Star => path.push("_".to_string()),
                Tok::Dot => {}
                Tok::LBrace => break,
                // `import a.b.this`, `import a.b.given` and the like name no
                // value this frontend can reach.
                _ => return,
            }
            i += 1;
        }
        if i >= end {
            // `import a.b._` — a wildcard, whose last segment is the marker
            // rather than a member. It opens the PREFIX.
            if path.last().map(String::as_str) == Some("_") {
                path.pop();
                if !path.is_empty() {
                    self.wildcards.push(path);
                }
                return;
            }
            // Scala 3's rename `import a.b.c as d` binds `d` to `a.b.c`, and
            // `import a.b.c as _` binds nothing.
            if path.len() >= 3 && path[path.len() - 2] == "as" {
                let local = path.pop().unwrap_or_default();
                path.pop(); // `as`
                if local != "_" && path.len() >= 2 {
                    self.imports.insert(local, path);
                }
                return;
            }
            // `import a.b.c` — the last segment is the selector, and also the
            // local name.
            if path.len() >= 2 {
                if let Some(local) = path.last().cloned() {
                    self.imports.insert(local, path);
                }
            }
            return;
        }
        // `import a.b.{ … }` — `path` is the prefix, and each selector extends
        // it by one segment.
        let prefix = path;
        if prefix.is_empty() {
            return;
        }
        let mut i = i + 1; // past `{`
        while i < end {
            let member = match &self.toks[i].kind {
                Tok::Ident(member) => member.clone(),
                // Scala 3's wildcard selector: `import a.{x, *}`.
                Tok::Star => "_".to_string(),
                _ => {
                    i += 1;
                    continue;
                }
            };
            // `x => y` (Scala 2) and `x as y` (Scala 3) rename; `x => _` and
            // `x as _` HIDE the name, and hiding one that was never bound is a
            // no-op here.
            let (local, next) = match self.toks.get(i + 1).map(|t| &t.kind) {
                Some(Tok::Ident(w)) if w == "as" => match self.toks.get(i + 2).map(|t| &t.kind) {
                    Some(Tok::Ident(alias)) => (alias.clone(), i + 3),
                    _ => (String::new(), i + 3),
                },
                Some(Tok::FatArrow) => match self.toks.get(i + 2).map(|t| &t.kind) {
                    Some(Tok::Ident(alias)) => (alias.clone(), i + 3),
                    _ => (String::new(), i + 3),
                },
                _ => (member.clone(), i + 1),
            };
            if member == "_" {
                self.wildcards.push(prefix.clone());
            } else if !local.is_empty() && local != "_" {
                let mut full = prefix.clone();
                full.push(member);
                self.imports.insert(local, full);
            }
            i = next;
        }
    }

    fn statement(&mut self) -> Result<Stmt, String> {
        let line = self.line();
        let mut kind = self.statement_kind()?;
        expand_statement_placeholders(&mut kind);
        Ok(Stmt { line, kind })
    }

    fn statement_kind(&mut self) -> Result<StmtKind, String> {
        match self.peek() {
            // A block-local `def`. Kept in place (rather than hoisted here) so
            // `crate::resolve` can scope it to the block that declared it.
            Tok::Def => Ok(StmtKind::DefDecl(self.parse_def()?)),
            Tok::If => self.if_stmt(),
            Tok::While => self.while_stmt(),
            // A `for` in statement position is the comprehension expression run
            // for effect (its `Vector`/`Unit` value is discarded).
            Tok::For => Ok(StmtKind::Expr(self.for_comprehension()?)),
            Tok::Val | Tok::Var => self.local_decl(),
            // `type T = Ty` / `opaque type T = Ty` / abstract `type T`.
            Tok::Ident(_) if self.at_type_decl() => self.type_decl(),
            // `lazy val x = e` in statement position. The modifier is dropped
            // everywhere else it may appear (it carries no runtime meaning on a
            // `def`, whose body is already only run when called); on a `val` it
            // is the whole point.
            Tok::Ident(w) if w == "lazy" && matches!(self.peek_at(1), Tok::Val | Tok::Var) => {
                self.advance();
                self.local_decl_lazy(true)
            }
            // `implicit val n: Int = 5` — an ordinary binding that ALSO enters
            // the implicit scope, which is what fills an `implicit` parameter
            // clause at a call site.
            // `given` in its four shapes — named or anonymous, by value or by
            // body. Each is an ordinary binding that ALSO enters the implicit
            // scope; see [`Parser::given_decl`].
            Tok::Ident(w) if w == "given" && self.starts_given() => self.given_decl(),
            // `extension (x: T) def m(…) = …`, and the braced form declaring
            // several methods on one receiver.
            Tok::Ident(w)
                if w == "extension" && matches!(self.peek_at(1), Tok::LParen | Tok::LBracket) =>
            {
                self.extension_decl()
            }
            // `implicit def i2s(i: Int): String = …` — an ordinary `def` that
            // ALSO registers a conversion from its parameter type to its
            // return type.
            Tok::Ident(w) if w == "implicit" && matches!(self.peek_at(1), Tok::Def) => {
                self.advance();
                let f = self.implicit_def()?;
                self.funcs.push(f);
                Ok(StmtKind::Expr(Expr::Tuple(Vec::new())))
            }
            Tok::Ident(w) if w == "implicit" && matches!(self.peek_at(1), Tok::Val | Tok::Var) => {
                self.advance();
                let decl = self.local_decl()?;
                self.register_implicit_local(&decl);
                Ok(decl)
            }
            Tok::Return => self.return_stmt(),
            // A block-local `import`/`export`. Only the top-level prologue
            // skipped these, so one inside a method body or an `extends App`
            // block was parsed as an EXPRESSION and reported the package as a
            // missing member (`value collection is not a member of Null`).
            //
            // Imports carry no runtime meaning here: unqualified names resolve
            // against the frontend's own tables regardless of what was imported,
            // exactly as the top-level ones already assume. So the clause is
            // consumed and the statement is the unit value.
            Tok::Ident(w) if w == "import" || w == "export" => {
                self.skip_import_clause();
                Ok(StmtKind::Expr(Expr::Tuple(Vec::new())))
            }
            Tok::LBrace => {
                self.advance();
                // A bare block is Scala's block *expression*: its value is its
                // last statement's, which matters when it is the trailing
                // statement of a `match` arm or a method body.
                Ok(StmtKind::Expr(Expr::Block(self.block()?)))
            }
            _ => self.simple_statement(),
        }
    }

    /// `return [expr]` — an early exit from the enclosing `def`. A bare `return`
    /// (followed by a statement separator or `}`) yields `Unit`.
    fn return_stmt(&mut self) -> Result<StmtKind, String> {
        self.eat(&Tok::Return)?;
        if self.is(&Tok::Newline)
            || self.is(&Tok::Semi)
            || self.is(&Tok::RBrace)
            || self.is(&Tok::Eof)
        {
            Ok(StmtKind::Return(None))
        } else {
            Ok(StmtKind::Return(Some(self.expression()?)))
        }
    }

    /// A `val`/`var` binding: `val x = e`, `var y: Int = e`.
    /// Whether the `given` at the cursor opens a DECLARATION rather than being
    /// an ordinary identifier. `given` is a soft keyword, so a program may use
    /// it as a name; a declaration is followed by a name, a type, or `(`.
    fn starts_given(&self) -> bool {
        matches!(self.peek_at(1), Tok::Ident(_) | Tok::LParen | Tok::LBracket)
    }

    /// A `given` declaration, in the four shapes Scala 3 writes it:
    ///
    /// ```text
    /// given Int = 5                      anonymous, by value
    /// given named: Double = 2.5          named, by value
    /// given Sh[Int] with { def … }       anonymous, by body
    /// given named: Sh[Int] with { def … } named, by body
    /// ```
    ///
    /// All four are one thing here: a binding of the declared TYPE, plus an
    /// entry in the implicit scope keyed by that type. The by-body form is a
    /// singleton `object` — the members it declares are exactly an object's,
    /// and an object already works as a value (`use(Inst)` dispatches its
    /// methods), which is what a type-class instance needs to be.
    ///
    /// An anonymous `given` still gets a name, because a call site fills a
    /// `using` clause by referencing one.
    fn given_decl(&mut self) -> Result<StmtKind, String> {
        self.advance(); // `given`
        if let Some(kind) = self.conditional_given()? {
            return Ok(kind);
        }
        // `given name: Ty` vs `given Ty` — only a `:` after the first
        // identifier makes it a name.
        let named = matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::Colon);
        let name = if named {
            let n = self.ident()?;
            self.eat(&Tok::Colon)?;
            n
        } else {
            self.givens += 1;
            format!("given${}", self.givens)
        };
        let ty = self.type_ref_stop_with()?;
        // `with { … }` — a type-class instance, whose body is an object's.
        if self.at_given_body() {
            let (body, methods) = self.given_body(&name, &[])?;
            self.declared.push(name.clone());
            self.objects.push(ObjectDecl {
                name: name.clone(),
                is_case: false,
                parents: vec![base_type_name(&ty)],
                body,
                super_args: Vec::new(),
                methods,
            });
            self.add_given(&name, &ty);
            // A `given Ordering[C] with { def compare … }` is `C`'s default
            // ordering from here on; the statement registers the instance.
            if let Some(elem) = ordering_elem(&ty) {
                return Ok(StmtKind::Expr(Expr::Call {
                    name: ORDERING_REG.to_string(),
                    args: vec![Expr::Var(name), Expr::Str(elem)],
                    line: self.line(),
                }));
            }
            // The object is a declaration, not a statement.
            return Ok(StmtKind::Expr(Expr::Tuple(Vec::new())));
        }
        self.eat(&Tok::Assign)?;
        self.skip_seps();
        let init = self.expression()?;
        // `given Conversion[A, B] = …` is a conversion as well as a given; it
        // is applied through the instance's `apply`.
        if let Some((from, to)) = conversion_args(&ty) {
            self.conversions.push(Conversion {
                from,
                to,
                via: name.clone(),
                is_value: true,
            });
        }
        self.add_given(&name, &ty);
        Ok(StmtKind::Local {
            is_val: true,
            is_lazy: false,
            ty: Some(ty),
            name,
            init: Some(init),
        })
    }

    /// `implicit def i2s(i: Int): String = …` (cursor on the `def`) — an
    /// ordinary `def` that ALSO registers a conversion from its parameter type
    /// to its return type.
    fn implicit_def(&mut self) -> Result<Func, String> {
        let f = self.parse_def()?;
        // One with nothing to pass explicitly PROVIDES an instance instead:
        // `implicit def optM[A](implicit m: Monoid[A]): Monoid[Option[A]]`.
        if f.sig.iter().all(|p| p.implicit_clause) {
            if let Some(result) = f.ret_ty.clone() {
                self.cond_givens.push(CondGiven {
                    name: f.name.clone(),
                    is_def: true,
                    tparams: f.type_params.clone(),
                    result,
                    needs: f.sig.iter().filter_map(|p| p.ty.clone()).collect(),
                });
            }
            return Ok(f);
        }
        if let (Some(from), Some(to)) = (f.sig.first().and_then(|p| p.ty.clone()), f.ret_ty.clone())
        {
            self.conversions.push(Conversion {
                from,
                to,
                via: f.name.clone(),
                is_value: false,
            });
        }
        Ok(f)
    }

    /// `implicit val n: Int = 5` — an ordinary binding that ALSO enters the
    /// implicit scope under its declared type.
    fn register_implicit_local(&mut self, decl: &StmtKind) {
        if let StmtKind::Local {
            name, ty: Some(ty), ..
        } = decl
        {
            self.add_given(name, ty);
        }
    }

    fn add_given(&mut self, name: &str, ty: &str) {
        let given = (name.to_string(), ty.to_string());
        self.implicits.push(given.clone());
        self.fresh_givens.push(given);
    }

    /// The declared parent types of the `object` at the cursor, with their type
    /// arguments (`Show[Int]`), read without consuming anything. An `implicit
    /// object IS extends Show[Int]` is a given of each of them: its singleton
    /// type conforms to every parent, which is what a `using Show[Int]` asks
    /// for. [`Self::parents_clause`] keeps only the bare names, so the full
    /// spellings are read here on a scratch cursor.
    fn object_parent_types(&mut self) -> Vec<String> {
        let start = self.pos;
        let mut tys = Vec::new();
        if self.is(&Tok::Object) {
            self.advance();
            if self.ident().is_ok() && self.is(&Tok::Extends) {
                self.advance();
                while let Ok(ty) = self.type_ref_stop_with() {
                    tys.push(ty);
                    // A superclass's constructor arguments.
                    let mut depth = 0;
                    while self.is(&Tok::LParen) || depth > 0 {
                        match self.advance() {
                            Tok::LParen => depth += 1,
                            Tok::RParen => depth -= 1,
                            Tok::Eof => break,
                            _ => {}
                        }
                    }
                    if !matches!(self.peek(), Tok::Ident(w) if w == "with") {
                        break;
                    }
                    self.advance();
                }
            }
        }
        self.pos = start;
        tys
    }

    /// The signature of a given written with a `using` clause (cursor just past
    /// `given`): `given show[A](using s: Show[A]): Show[List[A]]`. `None`
    /// (cursor unmoved) for an ordinary given.
    fn using_given(&mut self) -> Result<Option<GivenSig>, String> {
        let start = self.pos;
        let named = matches!(self.peek(), Tok::Ident(_))
            && matches!(self.peek_at(1), Tok::LBracket | Tok::LParen);
        if !named && !self.is(&Tok::LBracket) {
            return Ok(None);
        }
        let name = named.then(|| self.ident()).transpose()?;
        let (tparams, bounds) = self.type_param_clause()?;
        let mut needs = self.using_clauses("given$arg")?;
        for bound in bounds {
            let name = bound.name;
            needs.push((
                name.unwrap_or_else(|| format!("given$arg{}", needs.len())),
                bound.ty,
            ));
        }
        if !self.is(&Tok::Colon) {
            self.pos = start;
            return Ok(None);
        }
        self.advance();
        Ok(Some(GivenSig {
            name,
            tparams,
            needs,
            ty: self.type_ref_stop_with()?,
        }))
    }

    /// The signature of a given written with its conditions before an arrow
    /// (cursor just past `given`): `given [A: Show] => Show[List[A]]`, `given
    /// ord: [A] => (o: Ord[A]) => Ord[List[A]]`, `given (c: Config) => Db`.
    /// `None` (cursor unmoved) when it has no conditions.
    fn arrow_given(&mut self) -> Result<Option<GivenSig>, String> {
        let start = self.pos;
        let named = matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::Colon);
        let name = named.then(|| self.ident()).transpose()?;
        if named {
            self.advance();
        }
        let (mut tparams, mut bounds) = (Vec::new(), Vec::new());
        if self.is(&Tok::LBracket) {
            (tparams, bounds) = self.type_param_clause()?;
            if !self.is(&Tok::FatArrow) {
                self.pos = start;
                return Ok(None);
            }
            self.advance();
        }
        let mut needs = Vec::new();
        for b in bounds {
            let n = b
                .name
                .unwrap_or_else(|| format!("given$arg{}", needs.len()));
            needs.push((n, b.ty));
        }
        let mut conditions = 0;
        while let Some(after) = self.given_condition_end() {
            self.given_condition(&mut needs)?;
            self.pos = after;
            conditions += 1;
        }
        if tparams.is_empty() && conditions == 0 {
            self.pos = start;
            return Ok(None);
        }
        let ty = self.type_ref_stop_with()?;
        Ok(Some(GivenSig {
            name,
            tparams,
            needs,
            ty,
        }))
    }

    /// The position just past the `=>` that ends the given condition at the
    /// cursor: a parenthesized clause or a single type.
    fn given_condition_end(&mut self) -> Option<usize> {
        let start = self.pos;
        if self.is(&Tok::LParen) {
            self.skip_paren_group();
        } else if self.type_ref_inner(false, true, false).is_err() {
            self.pos = start;
            return None;
        }
        let end = self.is(&Tok::FatArrow).then_some(self.pos + 1);
        self.pos = start;
        end
    }

    /// One condition of a given, added to `needs`: `Show[A]`, `(Show[A],
    /// Show[B])` or `(ord: Ord[A])`.
    fn given_condition(&mut self, needs: &mut Vec<(String, String)>) -> Result<(), String> {
        let clause = self.is(&Tok::LParen);
        if clause {
            self.advance();
        }
        while !self.is(&Tok::RParen) {
            let named =
                matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::Colon);
            let name = if named {
                let n = self.ident()?;
                self.advance();
                n
            } else {
                format!("given$arg{}", needs.len())
            };
            needs.push((name, self.type_ref_inner(clause, false, false)?));
            if !self.is(&Tok::Comma) {
                break;
            }
            self.advance();
        }
        Ok(())
    }

    /// `given name[A](using s: Show[A]): Show[List[A]] with { … }` — a
    /// CONDITIONAL given (cursor just past `given`): an instance that exists for
    /// every `A` with a `Show[A]` in scope. Declared as a class whose
    /// constructor takes the `using` instances, and registered so implicit
    /// resolution can build `new name(…)` for a concrete type. `None` (cursor
    /// unmoved) for an ordinary given.
    fn conditional_given(&mut self) -> Result<Option<StmtKind>, String> {
        let Some(GivenSig {
            name,
            tparams,
            needs,
            ty,
        }) = (match self.arrow_given()? {
            Some(sig) => Some(sig),
            None => self.using_given()?,
        })
        else {
            return Ok(None);
        };
        let name = name.unwrap_or_else(|| {
            self.givens += 1;
            format!("given${}", self.givens)
        });
        let (params, param_tys): (Vec<String>, Vec<String>) = needs.into_iter().unzip();
        let line = self.line();
        // `given [A](using Show[A]): Show[Option[A]] = expr` — an instance per
        // resolution, so a function of the `using` instances.
        let is_def = self.is(&Tok::Assign);
        if is_def {
            self.advance();
            self.skip_seps();
            let body = self.expression()?;
            self.func_owners
                .insert(name.clone(), self.type_path.clone());
            self.funcs.push(Func {
                name: name.clone(),
                sig: param_tys
                    .iter()
                    .map(|t| ParamSig {
                        ty: Some(t.clone()),
                        implicit_clause: true,
                        ..ParamSig::default()
                    })
                    .collect(),
                params,
                type_params: tparams.clone(),
                ret_ty: Some(ty.clone()),
                captured: 0,
                body: vec![Stmt {
                    line,
                    kind: StmtKind::Expr(body),
                }],
                is_abstract: false,
            });
        } else {
            if !self.at_given_body() {
                return Err(format!(
                    "scalars: a conditional given needs a `with {{ … }}` body or `= …` (line {line})"
                ));
            }
            let (body, methods) = self.given_body(&name, &tparams)?;
            let n = params.len();
            if n > 0 {
                self.ctor_implicits.insert(
                    name.clone(),
                    CtorImplicits {
                        first: 0,
                        tparams: tparams.clone(),
                        param_tys: param_tys.iter().cloned().map(Some).collect(),
                    },
                );
            }
            self.declare_class(
                ClassDecl {
                    name: name.clone(),
                    is_case: false,
                    is_trait: false,
                    parents: vec![base_type_name(&ty)],
                    super_args: Vec::new(),
                    field_names: params.clone(),
                    params,
                    param_by_name: vec![false; n],
                    param_tys: param_tys.iter().cloned().map(Some).collect(),
                    param_defaults: vec![None; n],
                    first_list: None,
                    body,
                    methods,
                    captures: Vec::new(),
                },
                line,
            )?;
        }
        self.cond_givens.push(CondGiven {
            name,
            is_def,
            tparams,
            result: ty,
            needs: param_tys,
        });
        Ok(Some(StmtKind::Expr(Expr::Tuple(Vec::new()))))
    }

    /// Whether a given's body follows, stepping over the `with` that may
    /// introduce it (`given Show[Int] with { … }`, or `given Show[Int]:` and its
    /// members on the deeper lines).
    fn at_given_body(&mut self) -> bool {
        if matches!(self.peek(), Tok::Ident(w) if w == "with") {
            self.advance();
        }
        self.is(&Tok::LBrace)
    }

    /// The `{ … }` body of the given `name`, read as an object's members.
    fn given_body(
        &mut self,
        name: &str,
        tparams: &[String],
    ) -> Result<(Vec<Stmt>, Vec<Func>), String> {
        let mut body = Vec::new();
        let mut methods = Vec::new();
        self.eat(&Tok::LBrace)?;
        self.skip_seps();
        while !self.is(&Tok::RBrace) && !self.is(&Tok::Eof) {
            self.skip_member_modifiers();
            if self.is(&Tok::Def) {
                methods.push(self.parse_def()?);
            } else if self.at_extension() {
                methods.extend(self.member_extension(name, tparams)?);
            } else {
                body.push(self.statement()?);
            }
            self.skip_seps();
        }
        self.eat(&Tok::RBrace)?;
        Ok((body, methods))
    }

    /// An `extension (x: T) def m(…) = …` block.
    ///
    /// Each method becomes an ordinary top-level `def` whose FIRST parameter is
    /// the receiver, and an entry recording which receiver type and method name
    /// select it. `extension (x: Int) def dbl = x * 2` is
    /// `def extension$Int$dbl(x: Int) = x * 2`, and `3.dbl` compiles to a call
    /// of it — so an extension costs nothing a normal call does not, and needs
    /// no dispatch at run time.
    fn extension_decl(&mut self) -> Result<StmtKind, String> {
        let group = self.extension_group()?;
        for mut f in group.methods {
            let hoisted = format!("extension${}${}", base_type_name(&group.recv_ty), f.name);
            self.extensions.push((
                extension_receiver_key(&group.recv_ty, &group.tparams),
                f.name.clone(),
                hoisted.clone(),
            ));
            self.func_owners
                .insert(hoisted.clone(), self.type_path.clone());
            f.name = hoisted;
            self.funcs.push(f);
        }
        // A declaration, not a statement.
        Ok(StmtKind::Expr(Expr::Tuple(Vec::new())))
    }

    /// An `extension` clause that is a MEMBER of the type `owner` (`trait
    /// Show[A] { extension (a: A) def shown: String }`, or the body of a `given
    /// … with`): methods of the type whose first parameter is the receiver, as
    /// scalac compiles them. `x.shown` reaches one through an instance of
    /// `owner` in the implicit scope.
    fn member_extension(
        &mut self,
        owner: &str,
        owner_tparams: &[String],
    ) -> Result<Vec<Func>, String> {
        let group = self.extension_group()?;
        for f in &group.methods {
            self.member_extensions.push(MemberExtension {
                owner: owner.to_string(),
                owner_tparams: owner_tparams.to_vec(),
                name: f.name.clone(),
                recv_ty: group.recv_ty.clone(),
                tparams: group.tparams.clone(),
            });
        }
        Ok(group.methods)
    }

    /// Parse an `extension` clause (cursor on `extension`): each method with
    /// the receiver prepended to its parameters, still under its own name.
    fn extension_group(&mut self) -> Result<ExtensionGroup, String> {
        self.advance(); // `extension`
                        // An extension may itself be generic (`extension [A](xs: List[A])`).
        let (tparams, bounds) = self.type_param_clause()?;
        self.eat(&Tok::LParen)?;
        let recv_name = self.ident()?;
        self.eat(&Tok::Colon)?;
        let recv_ty = self.type_ref()?;
        self.eat(&Tok::RParen)?;
        // `extension [A](xs: List[A])(using s: Show[A])` — the extension's own
        // `using` clause, which every method it declares takes as well, and so
        // do its context bounds.
        let mut using = self.using_clauses("ext$using")?;
        for bound in bounds {
            let name = bound.name;
            using.push((
                name.unwrap_or_else(|| format!("ext$using{}", using.len())),
                bound.ty,
            ));
        }
        let braced = self.is(&Tok::LBrace);
        if braced {
            self.advance();
            self.skip_seps();
        }
        let mut methods = Vec::new();
        loop {
            self.skip_member_modifiers();
            if !self.is(&Tok::Def) {
                break;
            }
            let mut f = self.parse_def()?;
            // The receiver is prepended as the first parameter, so the body's
            // reference to it resolves like any other.
            f.params.insert(0, recv_name.clone());
            f.sig.insert(
                0,
                ParamSig {
                    ty: Some(recv_ty.clone()),
                    ..ParamSig::default()
                },
            );
            // The extension's `using` instances follow the method's explicit
            // parameters (ahead of its own `using` clause), so an implicit fill
            // at the call site supplies them after the written arguments.
            let at = f
                .sig
                .iter()
                .position(|p| p.implicit_clause)
                .unwrap_or(f.sig.len());
            for (k, (p, ty)) in using.iter().enumerate() {
                f.params.insert(at + k, p.clone());
                f.sig.insert(
                    at + k,
                    ParamSig {
                        ty: Some(ty.clone()),
                        implicit_clause: true,
                        ..ParamSig::default()
                    },
                );
            }
            for tp in &tparams {
                if !f.type_params.contains(tp) {
                    f.type_params.push(tp.clone());
                }
            }
            methods.push(f);
            if !braced {
                break;
            }
            self.skip_seps();
        }
        if braced {
            self.eat(&Tok::RBrace)?;
        }
        Ok(ExtensionGroup {
            tparams,
            recv_ty,
            methods,
        })
    }

    /// The `(using s: Show[A], Ord[A])` clauses at the cursor, as `(name, type)`
    /// pairs. An anonymous parameter is named `anon` and its position.
    fn using_clauses(&mut self, anon: &str) -> Result<Vec<(String, String)>, String> {
        let mut out: Vec<(String, String)> = Vec::new();
        while self.is(&Tok::LParen) && matches!(self.peek_at(1), Tok::Ident(w) if w == "using") {
            self.advance();
            self.advance();
            loop {
                let named =
                    matches!(self.peek(), Tok::Ident(_)) && matches!(self.peek_at(1), Tok::Colon);
                let name = if named {
                    let n = self.ident()?;
                    self.advance();
                    n
                } else {
                    format!("{anon}{}", out.len())
                };
                out.push((name, self.type_ref()?));
                if !self.is(&Tok::Comma) {
                    break;
                }
                self.advance();
            }
            self.eat(&Tok::RParen)?;
        }
        Ok(out)
    }

    fn local_decl(&mut self) -> Result<StmtKind, String> {
        self.local_decl_lazy(false)
    }

    /// The same, told whether a `lazy` modifier preceded the `val`.
    fn local_decl_lazy(&mut self, is_lazy: bool) -> Result<StmtKind, String> {
        let is_val = matches!(self.peek(), Tok::Val);
        self.advance(); // val/var
                        // A pattern definition — `val (a, b) = pair`, `val Some(x) = opt`.
                        // Recognized by a non-identifier start, or by an identifier that a
                        // pattern would treat as a constructor/stable id rather than a binder.
        if self.starts_pattern_decl() {
            let pat = self.pattern()?;
            self.eat(&Tok::Assign)?;
            let line = self.line();
            let e = self.expression()?;
            // `val Some(x) = opt: @unchecked` — the ascription Scala 3 asks for
            // on a refutable pattern definition.
            let init = self.ascription_tail(e, line)?;
            return Ok(StmtKind::Destructure { pat, init });
        }
        let name = self.ident()?;
        // `val a, b: T = e` — each name gets its OWN evaluation of `e`, in order.
        // Each further name becomes a declaration of its own.
        let mut others = Vec::new();
        while self.is(&Tok::Comma) {
            self.advance();
            others.push(self.ident()?);
        }
        let tail = self.pos;
        let ty = if self.is(&Tok::Colon) {
            self.advance();
            Some(self.type_ref()?)
        } else {
            None
        };
        let init = if self.is(&Tok::Assign) {
            self.advance();
            let line = self.line();
            let e = match &ty {
                Some(t) if self.at_default_init() => {
                    self.advance();
                    default_value(t)
                }
                _ => self.expression()?,
            };
            // `val n = 3: Long` — the bare ascription form. A `:` cannot start
            // the next statement, so it can only continue this initializer.
            let e = self.ascription_tail(e, line)?;
            // `val f = (a: Int, b: Int) => a * b`: the written parameter types
            // type the body, and `f`'s calls.
            let literal = matches!(&e, Expr::Lambda { params, .. } if !params.is_empty());
            Some(
                match self.literal_type.take().filter(|_| literal && ty.is_none()) {
                    Some(t) => Expr::Call {
                        name: TYPED.to_string(),
                        args: vec![e, Expr::Str(t)],
                        line,
                    },
                    None => e,
                },
            )
        } else {
            None
        };
        self.redeclare(others, is_val, is_lazy, tail);
        Ok(StmtKind::Local {
            is_val,
            is_lazy,
            ty,
            name,
            init,
        })
    }

    /// Queue a declaration for each of `names` ahead of the cursor, repeating
    /// the `: T = e` that spans the tokens from `tail` to the cursor.
    fn redeclare(&mut self, names: Vec<String>, is_val: bool, is_lazy: bool, tail: usize) {
        let (at, line) = (self.pos, self.toks[tail].line);
        let spec = self.toks[tail..at].to_vec();
        let mut queued = Vec::new();
        for name in names {
            let head = [
                Some(Tok::Semi),
                is_lazy.then(|| Tok::Ident("lazy".to_string())),
                Some(if is_val { Tok::Val } else { Tok::Var }),
                Some(Tok::Ident(name)),
            ];
            queued.extend(head.into_iter().flatten().map(|kind| Token {
                kind,
                line,
                quoted: false,
            }));
            queued.extend(spec.iter().cloned());
        }
        self.toks.splice(at..at, queued);
    }

    /// Whether the cursor is on the `_` of `var x: T = _`, the field's default
    /// value, rather than on a placeholder.
    fn at_default_init(&self) -> bool {
        matches!(self.peek(), Tok::Ident(w) if w == "_")
            && matches!(
                self.peek_at(1),
                Tok::Newline | Tok::Semi | Tok::RBrace | Tok::Eof
            )
    }

    /// Whether the token after `val`/`var` starts a PATTERN definition rather
    /// than a plain binder. `(` opens a tuple pattern; a capitalized identifier
    /// followed by more pattern is a constructor (`Some(x)`) pattern; any
    /// identifier followed by `(` is an extractor pattern whatever its case
    /// (`val date(y, m, d) = s` with `val date = "…".r`), and any identifier
    /// followed by `::`, `+:` or `:+` is an infix pattern. A bare identifier
    /// before `=` or `:` is the ordinary `val x = …` — capitalized or not, since Scala
    /// reads a lone identifier in a `val` as a binder (`val Pat = "…".r`).
    fn starts_pattern_decl(&self) -> bool {
        match self.peek() {
            Tok::LParen | Tok::InterpStr { .. } => true,
            Tok::Ident(n) => {
                let binder = matches!(self.peek_at(1), Tok::Assign | Tok::Colon | Tok::Comma);
                (n.chars().next().is_some_and(char::is_uppercase) && !binder)
                    || matches!(self.peek_at(1), Tok::ColonColon | Tok::At | Tok::LParen)
                    || matches!(self.peek_at(1), Tok::Op(o) if o == "+:" || o == ":+" || o == "*:")
            }
            _ => false,
        }
    }

    /// Consume a type reference after `:` (`Int`, `Array[String]`, `a.b.C`) and
    /// return it as a string for diagnostics. Types do not gate execution.
    /// A type reference that may include a function-type arrow (`Int => Int`).
    /// Used everywhere a `=>` after the type is unambiguously part of the type
    /// (`val`/`def`/parameter/lambda-parameter annotations).
    fn type_ref(&mut self) -> Result<String, String> {
        self.type_ref_inner(true, false, false)
    }

    /// A type reference that STOPS at a following `with`, for `given Ty with
    /// { … }`. `with` is an identifier to the lexer, so the ordinary reader
    /// appends it to the type and `given Sh[Int] with` became the type
    /// `Sh[Int]with`.
    fn type_ref_stop_with(&mut self) -> Result<String, String> {
        self.type_ref_inner(true, true, false)
    }

    /// A type reference in a context where a following `=>` is NOT part of the
    /// type (a `case name: Type =>` pattern, where `=>` is the arm separator).
    fn type_ref_no_arrow(&mut self) -> Result<String, String> {
        self.type_ref_inner(false, false, true)
    }

    fn type_ref_inner(
        &mut self,
        allow_arrow: bool,
        stop_with: bool,
        stop_union: bool,
    ) -> Result<String, String> {
        let mut s = String::new();
        // `[A] => A => List[A]` is read as the function type it erases to.
        if allow_arrow {
            self.skip_poly_clause();
        }
        loop {
            match self.peek().clone() {
                Tok::Ident(w) if stop_with && !s.is_empty() && (w == "with" || w == "as") => break,
                // A UNION or INTERSECTION type — `Int | String`, `A & B`. Both
                // are kept verbatim: the runtime is dynamically typed, so what
                // they constrain is checked by the `match` a program writes
                // against them, and the annotation itself is diagnostic. Only
                // accepted mid-type, so a `|` that starts one is still an
                // operator.
                // In PATTERN position a bare `|` is Scala's alternation, not a
                // union type: `case _: Int | _: Double =>` is two patterns. Read
                // as a type it swallowed the separator and the next pattern with
                // it, and the arm then failed to parse at all. A union type is
                // still writable there — parenthesized, as `case x: (Int | Long)`,
                // which comes through the bracket/paren group intact.
                Tok::Op(o) if stop_union && (o == "|" || o == "&") => break,
                Tok::Op(o) if !s.is_empty() && (o == "|" || o == "&") => {
                    s.push_str(&o);
                    self.advance();
                }
                Tok::Ident(w) => {
                    s.push_str(&w);
                    self.advance();
                }
                Tok::Dot => {
                    s.push('.');
                    self.advance();
                }
                // A type-argument clause. Its CONTENTS are kept, not just the
                // brackets: `List[Int]` is the only place the element type of a
                // collection is written down, and that element type is what
                // types a lambda parameter traversing it and what `.sum`
                // answers. Nested arguments (`List[List[Int]]`) nest verbatim.
                Tok::LBracket => {
                    let mut depth = 0;
                    loop {
                        let t = self.advance();
                        match &t {
                            Tok::LBracket => depth += 1,
                            Tok::RBracket => depth -= 1,
                            Tok::Eof => break,
                            _ => {}
                        }
                        s.push_str(&type_tok_text(&t));
                        if depth == 0 {
                            break;
                        }
                    }
                }
                // A function type: `Int => Int`, `(Int, Int) => Int`. The `=>`
                // and its result type are consumed so the following `= <init>`
                // parses (the type is diagnostic-only). Suppressed in a pattern,
                // where `=>` is the arm separator.
                arrow if allow_arrow && arrow.is_arrow() => {
                    s.push_str(&type_tok_text(&arrow));
                    self.advance();
                }
                // A parenthesized type group: the parameter list of a function
                // type (`(Int, Int) => Int`) or a TUPLE type (`(Int, String)`).
                // Balanced here (it is not a lambda — this is a type position),
                // and kept with its CONTENTS, because a typed pattern written
                // `case t: (Int, Int)` has nothing else to say how wide the tuple
                // is. Collapsing the group to `()` lost that, and the pattern
                // then tested against a type name no value has.
                Tok::LParen => {
                    let mut depth = 0;
                    loop {
                        let t = self.advance();
                        match &t {
                            Tok::LParen => depth += 1,
                            Tok::RParen => depth -= 1,
                            Tok::Eof => break,
                            _ => {}
                        }
                        s.push_str(&type_tok_text(&t));
                        if depth == 0 {
                            break;
                        }
                    }
                }
                _ => break,
            }
        }
        if s.is_empty() {
            return Err(format!(
                "scalars: expected a type after `:` on line {}",
                self.line()
            ));
        }
        Ok(self.expand_type_aliases(s))
    }

    /// Replace every alias name in a type text with what it stands for.
    fn expand_type_aliases(&self, ty: String) -> String {
        if self.type_aliases.is_empty() && self.numeric_aliases.is_empty() {
            return ty;
        }
        let mut out = String::with_capacity(ty.len());
        let mut word = String::new();
        let mut after_dot = false;
        let flush = |word: &mut String, out: &mut String, after_dot: bool| {
            match self.type_aliases.get(word.as_str()) {
                Some((params, full)) if params.is_empty() && !after_dot => out.push_str(full),
                // `Types.Id`, or an `Id` declared further on.
                _ => match self.numeric_aliases.get(word.as_str()) {
                    Some(full) => {
                        let path = |c: char| c.is_alphanumeric() || matches!(c, '_' | '$' | '.');
                        out.truncate(out.trim_end_matches(path).len());
                        out.push_str(full);
                    }
                    None => out.push_str(word),
                },
            }
            word.clear();
        };
        for c in ty.chars() {
            if c.is_alphanumeric() || c == '_' || c == '$' {
                word.push(c);
                continue;
            }
            flush(&mut word, &mut out, after_dot);
            after_dot = c == '.';
            out.push(c);
        }
        flush(&mut word, &mut out, after_dot);
        for (name, (params, full)) in &self.type_aliases {
            if !params.is_empty() {
                out = expand_applied_alias(out, name, params, full);
            }
        }
        out
    }

    /// Whether the cursor is on `type Name` or `opaque type Name`.
    fn at_type_decl(&self) -> bool {
        match self.peek() {
            Tok::Ident(w) if w == "type" => matches!(self.peek_at(1), Tok::Ident(_)),
            Tok::Ident(w) if w == "opaque" => {
                matches!(self.peek_at(1), Tok::Ident(t) if t == "type")
                    && matches!(self.peek_at(2), Tok::Ident(_))
            }
            _ => false,
        }
    }

    /// A type declaration in statement or member position: `type T = Ty`,
    /// `opaque type T = Ty`, or an abstract `type T` / `type T <: Bound`.
    /// A concrete alias is recorded for [`Parser::expand_type_aliases`]; an
    /// abstract one only shadows an alias of the same name. The declaration
    /// itself is no runtime statement.
    fn type_decl(&mut self) -> Result<StmtKind, String> {
        let opaque = matches!(self.peek(), Tok::Ident(w) if w == "opaque");
        if opaque {
            self.advance();
        }
        self.advance(); // `type`
        let name = self.ident()?;
        let (params, _) = self.type_param_clause()?;
        self.type_aliases.remove(&name);
        if self.is(&Tok::Assign) {
            self.advance();
            self.skip_seps();
            let ty = self.type_ref()?;
            if params.is_empty() || !opaque {
                self.type_aliases.insert(name, (params, ty));
            }
        } else {
            // Bounds (`<: B`, `>: B`) carry nothing the runtime uses.
            while !matches!(
                self.peek(),
                Tok::Newline | Tok::Semi | Tok::RBrace | Tok::Eof
            ) {
                self.advance();
            }
        }
        Ok(StmtKind::Expr(Expr::Block(Vec::new())))
    }

    /// Whether the cursor is at an assignment target (`ident <assign-op>`), used
    /// to route a lambda body like `x => acc += x` through statement parsing.
    fn assignment_ahead(&self) -> bool {
        matches!(self.peek(), Tok::Ident(_))
            && self
                .toks
                .get(self.pos + 1)
                .is_some_and(|t| assign_op(&t.kind).is_some())
    }

    /// Assignment (`x = e`, `x += e`) or a bare expression statement.
    fn simple_statement(&mut self) -> Result<StmtKind, String> {
        let start = self.pos;
        if let Some(kind) = self.name_assignment()? {
            if !self.at_chained_assignment() {
                return Ok(kind);
            }
            self.pos = start;
        }
        let e = self.expression()?;
        self.finish_statement(e)
    }

    /// `name op= value` or `name = value`, when the cursor is on one.
    fn name_assignment(&mut self) -> Result<Option<StmtKind>, String> {
        if let Tok::Ident(name) = self.peek().clone() {
            let next = self.toks[self.pos + 1].kind.clone();
            // `xs ++= ys` / `xs --= ys` have no arithmetic reading at all: they
            // are the growable-collection methods, so they lower as calls.
            if let Tok::OpAssign(op) = next {
                let line = self.line();
                self.advance(); // name
                self.advance(); // op
                let value = self.assigned_value()?;
                let expands = expanding_op_assign(&op);
                if let Some(sym) = expands.filter(|_| !self.user_operators.contains(&op)) {
                    return op_assign_stmt(Expr::Var(name), sym, value, line).map(Some);
                }
                return Ok(Some(StmtKind::Expr(Expr::Method {
                    recv: Box::new(Expr::Var(name)),
                    name: op,
                    args: vec![value],
                    line,
                })));
            }
            if let Some(op) = assign_op(&next) {
                self.advance(); // name
                self.advance(); // op
                let value = self.assigned_value()?;
                return Ok(Some(StmtKind::Assign { name, op, value }));
            }
        }
        Ok(None)
    }

    /// The tail of [`Parser::simple_statement`]: an already-parsed expression
    /// followed by an assignment or compound-assignment operator becomes the
    /// assignment statement it is; anything else is an expression statement.
    fn finish_statement(&mut self, e: Expr) -> Result<StmtKind, String> {
        // A compound assignment whose target is not a plain name — `a(i) += 1`,
        // `m(k) *= 2`, `obj.field += 1`. `expression` reads those as the
        // [`Expr::CompoundAssign`] they are in Scala; in STATEMENT position
        // nothing reads the value, so unwrap back to the statement forms rather
        // than lowering a result slot that would only be discarded. The target
        // is kept whole so the compiler still evaluates its receiver and indices
        // exactly once.
        if let Expr::CompoundAssign {
            target,
            op,
            value,
            line: _,
        } = e
        {
            return Ok(match *target {
                // `(n) += 1` and the like: the bare-name form is normally caught
                // above, before `expression` ever runs.
                Expr::Var(name) => StmtKind::Assign {
                    name,
                    op,
                    value: *value,
                },
                place => StmtKind::PlaceAssign {
                    place,
                    op,
                    value: *value,
                },
            });
        }
        // `a(i) = v` — Scala's element-assignment sugar for `a.update(i, v)`.
        // The indexing form reaches here either as a bare call (`a(i)`, from
        // `primary`) or as an `apply` on a computed receiver (`xs.head(i)`).
        if self.is(&Tok::Assign) {
            let (recv, mut args, line) = match e {
                Expr::Call { name, args, line } => (Expr::Var(name), args, line),
                Expr::Method {
                    recv,
                    ref name,
                    ref args,
                    line,
                } if name == "apply" => (*recv.clone(), args.clone(), line),
                // `obj.field = v` — a selection with NO argument list is a
                // `var` write, not `update` sugar. It is the `op=` forms'
                // target with `=` as the operator, so it takes the same
                // [`StmtKind::PlaceAssign`] lowering (which evaluates the
                // receiver once and routes an object's `val` to its global).
                place @ Expr::Method { .. } if selection_target(&place) => {
                    self.advance();
                    let value = self.expression()?;
                    return Ok(StmtKind::PlaceAssign {
                        place,
                        op: AssignOp::Assign,
                        value,
                    });
                }
                other => return Ok(StmtKind::Expr(other)),
            };
            self.advance();
            args.push(self.expression()?);
            return Ok(StmtKind::Expr(Expr::Method {
                recv: Box::new(recv),
                name: "update".to_string(),
                args,
                line,
            }));
        }
        Ok(StmtKind::Expr(e))
    }

    fn if_stmt(&mut self) -> Result<StmtKind, String> {
        self.eat(&Tok::If)?;
        let cond = self.if_condition()?;
        let then = self.braced_or_single()?;
        // A line break may precede `else`; the lexer does not separate before
        // `else`, but tolerate an explicit one defensively.
        let save = self.pos;
        self.skip_seps();
        let els = if self.is(&Tok::Else) {
            self.advance();
            self.braced_or_single()?
        } else {
            self.pos = save;
            vec![]
        };
        Ok(StmtKind::If { cond, then, els })
    }

    fn while_stmt(&mut self) -> Result<StmtKind, String> {
        self.eat(&Tok::While)?;
        // Scala 3's `while cond do body`, the condition unparenthesized.
        let cond = if self.soft_keyword_ahead("do") {
            let cond = self.expression()?;
            self.eat_soft_keyword("do")?;
            cond
        } else {
            self.eat(&Tok::LParen)?;
            let cond = self.expression()?;
            self.eat(&Tok::RParen)?;
            cond
        };
        let body = self.braced_or_single()?;
        Ok(StmtKind::While { cond, body })
    }

    /// Whether the soft keyword `word` (`then`, `do`) closes the construct the
    /// cursor is in: it appears at bracket depth 0 before the statement ends.
    /// That is what tells Scala 3's `if c then …` / `while c do …` from the
    /// parenthesized form, whose condition is the first `( … )` alone.
    fn soft_keyword_ahead(&self, word: &str) -> bool {
        let mut depth = 0i32;
        let mut i = self.pos;
        while let Some(t) = self.toks.get(i) {
            match &t.kind {
                Tok::LParen | Tok::LBracket | Tok::LBrace => depth += 1,
                Tok::RParen | Tok::RBracket | Tok::RBrace => {
                    depth -= 1;
                    if depth < 0 {
                        return false;
                    }
                }
                Tok::Ident(w) if depth == 0 && w == word => return true,
                Tok::Newline | Tok::Semi | Tok::Else | Tok::Eof if depth == 0 => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Consume the soft keyword `word`, which [`Self::soft_keyword_ahead`]
    /// found.
    fn eat_soft_keyword(&mut self, word: &str) -> Result<(), String> {
        match self.peek() {
            Tok::Ident(w) if w == word => {
                self.advance();
                Ok(())
            }
            other => Err(format!(
                "scalars: expected `{word}` but found {other:?} on line {}",
                self.line()
            )),
        }
    }

    /// `for (enums) [yield] body` — a range comprehension. With `yield` it is an
    /// [`Expr::ForYield`] (collects a `Vector`); without, an [`Expr::ForEach`]
    /// (side-effecting, `Unit`). Enumerators are `;`-separated inside the parens
    /// (the lexer suppresses newlines there, so `;` is the separator).
    fn for_comprehension(&mut self) -> Result<Expr, String> {
        self.eat(&Tok::For)?;
        // Scala accepts either bracketing for the enumerator group. Inside `( )`
        // the lexer suppresses line breaks, so `;` separates; inside `{ }` a line
        // break separates and `;` is optional. Scala 3 also takes them with no
        // bracket at all, up to `do`/`yield` (`for x <- xs do …`); an indented
        // enumerator block reaches here already braced by the optional-braces
        // pass.
        // A `(` that is followed, after its match, by `<-` is a tuple PATTERN
        // of the bracket-less form (`for (k, v) <- m do …`), not the bracket.
        let paren_pattern = self.is(&Tok::LParen) && {
            let mut depth = 0i32;
            let mut i = self.pos;
            loop {
                match self.toks.get(i).map(|t| &t.kind) {
                    Some(Tok::LParen) => depth += 1,
                    Some(Tok::RParen) => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    Some(Tok::Eof) | None => break,
                    _ => {}
                }
                i += 1;
            }
            matches!(self.toks.get(i + 1).map(|t| &t.kind), Some(Tok::LArrow))
        };
        let enums = if !paren_pattern && matches!(self.peek(), Tok::LBrace | Tok::LParen) {
            let braced = self.is(&Tok::LBrace);
            self.advance();
            let enums = self.for_enums(if braced {
                EnumsEnd::Brace
            } else {
                EnumsEnd::Paren
            })?;
            self.skip_seps();
            self.eat(if braced { &Tok::RBrace } else { &Tok::RParen })?;
            enums
        } else {
            self.for_enums(EnumsEnd::Keyword)?
        };
        // `do`/`yield` may start the line after an indented enumerator block,
        // where a separator was inferred before it.
        if self.is(&Tok::Newline)
            && matches!(self.peek_at(1), Tok::Ident(w) if w == "do" || w == "yield")
        {
            self.advance();
        }
        // `do` is Scala 3's marker for the side-effecting form, and optional
        // after a bracketed enumerator group.
        if matches!(self.peek(), Tok::Ident(w) if w == "do") {
            self.advance();
        }
        if matches!(self.peek(), Tok::Ident(w) if w == "yield") {
            self.advance();
            // A `yield` body is a value expression (or block expression).
            let body = self.branch_expr()?;
            Ok(Expr::ForYield {
                enums,
                body: Box::new(body),
            })
        } else {
            // A side-effecting body is a statement block, so assignments
            // (`for (i <- …) s += i`) parse as statements, not expressions.
            self.skip_seps();
            let body = if self.is(&Tok::LBrace) {
                self.advance();
                Expr::Block(self.block()?)
            } else {
                Expr::Block(vec![self.statement()?])
            };
            Ok(Expr::ForEach {
                enums,
                body: Box::new(body),
            })
        }
    }

    /// Parse the enumerator list of a `for`: generators (`pat <- source`, either
    /// a range or a collection) and `if` guards. In the parenthesized form an
    /// explicit `;` separates them; in the brace form a line break does too, and
    /// a guard may stand alone on its own line.
    fn for_enums(&mut self, end: EnumsEnd) -> Result<Vec<ForEnum>, String> {
        let braced = end == EnumsEnd::Brace;
        let mut out = Vec::new();
        loop {
            self.skip_seps();
            let at_end = match end {
                EnumsEnd::Brace => self.is(&Tok::RBrace),
                EnumsEnd::Paren => self.is(&Tok::RParen),
                EnumsEnd::Keyword => {
                    matches!(self.peek(), Tok::Ident(w) if w == "do" || w == "yield")
                }
            };
            if at_end {
                break;
            }
            // A guard on its own (`for { x <- xs; if x > 1 }`) filters the
            // generator before it.
            if self.is(&Tok::If) {
                self.advance();
                out.push(ForEnum::Guard(self.expression()?));
            } else if self.at_for_pattern_def() {
                // `(a, b) = e` — a destructuring value definition.
                let pat = self.pattern()?;
                self.eat(&Tok::Assign)?;
                out.push(ForEnum::ValPat {
                    pat,
                    value: self.expression()?,
                });
                while self.is(&Tok::If) {
                    self.advance();
                    out.push(ForEnum::Guard(self.expression()?));
                }
            } else if self.at_for_value_def() {
                // `y = e` (Scala also accepts the `val y = e` spelling) — a value
                // definition, in scope for every later enumerator and the body.
                if self.is(&Tok::Val) {
                    self.advance();
                }
                let name = self.ident()?;
                // A declared type is parsed and dropped, as everywhere else.
                if self.is(&Tok::Colon) {
                    self.advance();
                    self.type_ref()?;
                }
                self.eat(&Tok::Assign)?;
                out.push(ForEnum::Val {
                    name,
                    value: self.expression()?,
                });
                // Trailing `if` guards bind to the value just defined.
                while self.is(&Tok::If) {
                    self.advance();
                    out.push(ForEnum::Guard(self.expression()?));
                }
            } else {
                out.push(self.for_generator()?);
                // Trailing `if` guards bind to the generator just parsed.
                while self.is(&Tok::If) {
                    self.advance();
                    out.push(ForEnum::Guard(self.expression()?));
                }
            }
            // In the parenthesized form only an explicit `;` continues the list;
            // in the brace form the inferred line break does too.
            if self.is(&Tok::Semi) || (braced && self.is(&Tok::Newline)) {
                self.skip_seps();
            } else {
                break;
            }
        }
        Ok(out)
    }

    /// Whether the enumerator at the cursor is a destructuring value definition:
    /// a parenthesised pattern whose closing `)` is followed by a bare `=`.
    fn at_for_pattern_def(&self) -> bool {
        if !self.is(&Tok::LParen) {
            return false;
        }
        let mut depth = 0i32;
        let mut i = self.pos;
        while let Some(t) = self.toks.get(i) {
            match t.kind {
                Tok::LParen => depth += 1,
                Tok::RParen => {
                    depth -= 1;
                    if depth == 0 {
                        return matches!(self.toks.get(i + 1).map(|t| &t.kind), Some(Tok::Assign));
                    }
                }
                Tok::Eof => return false,
                _ => {}
            }
            i += 1;
        }
        false
    }

    /// Whether the enumerator at the cursor is a value definition (`y = e`,
    /// optionally spelled `val y = e` or typed `y: Int = e`) rather than a
    /// generator. Decided by scanning to the first `=` / `<-`: a `<-` first means
    /// a generator, and only a *bare* `=` (never `==`, which lexes as its own
    /// token) opens a definition.
    fn at_for_value_def(&self) -> bool {
        if self.is(&Tok::Val) {
            return true;
        }
        if !matches!(self.peek(), Tok::Ident(_)) {
            return false;
        }
        match self.peek_at(1) {
            Tok::Assign => true,
            // `y: T = e` — walk the type annotation, which cannot itself contain
            // an `=` or a `<-`, to the assignment.
            Tok::Colon => {
                let mut i = self.pos + 2;
                while let Some(t) = self.toks.get(i) {
                    match t.kind {
                        Tok::Assign => return true,
                        Tok::LArrow | Tok::Semi | Tok::Newline | Tok::Eof => return false,
                        _ => i += 1,
                    }
                }
                false
            }
            _ => false,
        }
    }

    /// One `pat <- source` generator. A parenthesized binder is a destructuring
    /// (tuple) pattern; a bare identifier is the usual binding.
    fn for_generator(&mut self) -> Result<ForEnum, String> {
        // Scala 3's `for (case pat <- xs)`: the pattern may fail, and a failing
        // element is filtered out rather than raising.
        let filtering = self.is(&Tok::Case);
        if filtering {
            self.advance();
        }
        // `Some(x) <- …` / `x: Int <- …` — a constructor or typed pattern, which
        // Scala 3 accepts (without filtering) when it cannot narrow the source.
        let structured = matches!(self.peek(), Tok::Ident(_))
            && matches!(self.peek_at(1), Tok::LParen | Tok::Colon | Tok::Dot);
        let pat = if filtering || structured || self.is(&Tok::LParen) {
            self.pattern()?
        } else {
            Pattern::Bind(self.ident()?)
        };
        self.eat(&Tok::LArrow)?;
        // `expression` already parses `a to b [by s]` as an infix range, so a
        // generator source is recognized by *shape*: a literal range over a plain
        // binder keeps the counted-loop lowering, anything else is a collection
        // generator desugared to `.map`/`.flatMap`.
        let src_line = self.line();
        let src = self.expression()?;
        // `x <- (expr): T` — an ascribed generator source.
        let src = self.ascription_tail(src, src_line)?;
        // A `Char`-literal endpoint makes the source a `NumericRange[Char]`, whose
        // elements are `Char`s, so it is iterated as the collection it is rather
        // than counted as integers.
        let char_range =
            |s: &Expr, e: &Expr| matches!(s, Expr::Char(_)) || matches!(e, Expr::Char(_));
        match (&pat, as_range(&src)) {
            (Pattern::Bind(name), Some((start, end, inclusive, step)))
                if !filtering && !char_range(&start, &end) =>
            {
                Ok(ForEnum::Gen {
                    name: name.clone(),
                    start,
                    end,
                    inclusive,
                    step,
                })
            }
            _ => Ok(ForEnum::GenColl {
                pat,
                coll: src,
                filtering,
            }),
        }
    }

    // ── expressions (precedence climbing) ─────────────────────────────────

    fn expression(&mut self) -> Result<Expr, String> {
        let assigned_operand = std::mem::take(&mut self.assigned_operand);
        // `inline if c then a else b` / `inline x match { … }` — a conditional
        // or match the reference reduces at compile time. Here the modifier is
        // dropped and the branch is chosen at run time — the same branch
        // whenever the condition is a constant or the scrutinee's static type
        // is its runtime class (documented in BUGS.md).
        if matches!(self.peek(), Tok::Ident(w) if w == "inline")
            && (matches!(self.peek_at(1), Tok::If)
                || (matches!(self.peek_at(1), Tok::Ident(_))
                    && matches!(self.peek_at(2), Tok::Match)))
        {
            self.advance();
        }
        // A function literal (`x => e`, `(a, b) => e`) is a complete expression.
        if self.at_lambda_start() {
            return self.lambda();
        }
        // `match` binds looser than every binary operator (`a + b match { … }`
        // matches on the sum), so it wraps the fully-parsed binary expression.
        let mut e = self.binary(0)?;
        // Alphanumeric infix method syntax: Scala reads `a m b` as `a.m(b)` for
        // any single-argument method — `xs contains 2`, `1 to n`, `s startsWith
        // "a"`. An alphanumeric operator binds looser than every symbolic one
        // (so `1 to n - 1` is `1 to (n - 1)`) and is left-associative
        // (`xs map f filter g` is `(xs.map(f)).filter(g)`).
        while let Tok::Ident(name) = self.peek().clone() {
            if !self.at_infix_operator(&name) {
                break;
            }
            let line = self.line();
            self.advance();
            let rhs = if self.at_lambda_start() {
                self.lambda()?
            } else if self.is(&Tok::LBrace) {
                self.brace_arg()?
            } else {
                self.binary(0)?
            };
            e = Expr::Method {
                recv: Box::new(e),
                name,
                args: vec![rhs],
                line,
            };
        }
        while self.is(&Tok::Match) {
            e = self.match_expr(e)?;
        }
        // A compound assignment, which in Scala is an EXPRESSION at the lowest
        // precedence of all — `println(buf += 1)`, `val r = (n -= 2)`. `=`
        // itself is not read here: a bare `=` after an expression is either the
        // `a(i) = v` update sugar or a named argument, both of which are decided
        // by their own callers.
        //
        // `++=`/`--=` have no arithmetic reading at all, so they need no
        // dedicated node — they are the growable method, and a method call is
        // already an expression with the receiver as its value.
        if assigned_operand {
            return Ok(e);
        }
        loop {
            match self.assignment_from(e)? {
                Ok(assigned) => e = assigned,
                Err(plain) => return Ok(plain),
            }
        }
    }

    /// The operand of an assignment operator, up to a further one.
    fn assigned_value(&mut self) -> Result<Expr, String> {
        self.assigned_operand = true;
        let value = self.expression();
        self.assigned_operand = false;
        value
    }

    /// Whether a further assignment operator chains onto the assignment just
    /// read.
    fn at_chained_assignment(&self) -> bool {
        match self.peek() {
            Tok::OpAssign(_) => true,
            Tok::Op(op) => is_assignment_name(op),
            t => assign_op(t).is_some_and(|op| op != AssignOp::Assign),
        }
    }

    /// `target op= value` as an expression, the cursor on the operator: `Ok` with
    /// the assignment, or `Err` with `target` when no such operator follows.
    /// Assignment operators chain to the left (`b += 1 += 2` is `(b += 1) += 2`).
    fn assignment_from(&mut self, e: Expr) -> Result<Result<Expr, Expr>, String> {
        let assigns = match self.peek() {
            Tok::OpAssign(op) => Some(op.clone()),
            Tok::Op(op) if is_assignment_name(op) => Some(op.clone()),
            _ => None,
        };
        if let Some(name) = assigns {
            let line = self.line();
            self.advance();
            let value = self.assigned_value()?;
            let expands = expanding_op_assign(&name);
            if let Some(sym) = expands.filter(|_| !self.user_operators.contains(&name)) {
                let kind = op_assign_stmt(e, sym, value, line)?;
                return Ok(Ok(Expr::Block(vec![Stmt { line, kind }])));
            }
            return Ok(Ok(Expr::Method {
                recv: Box::new(e),
                name,
                args: vec![value],
                line,
            }));
        }
        if let Some(op) = assign_op(self.peek()) {
            if op != AssignOp::Assign {
                let line = self.line();
                self.advance();
                let value = self.assigned_value()?;
                return Ok(Ok(Expr::CompoundAssign {
                    target: Box::new(e),
                    op,
                    value: Box::new(value),
                    line,
                }));
            }
        }
        Ok(Err(e))
    }

    /// Whether the identifier at the cursor is an infix method name rather than
    /// the start of the next construct.
    ///
    /// Two conditions decide it. First, `name` must not be one of Scala's *soft*
    /// keywords — the words the lexer hands back as identifiers (`yield`, `with`,
    /// `class`, `private`, …) and which legitimately follow a complete
    /// expression. Second, the token after it must be able to open an operand:
    /// a line break between the receiver and the name already rules the infix
    /// reading out, because the lexer only infers a [`Tok::Newline`] where one
    /// statement can end and another begin.
    fn at_infix_operator(&self, name: &str) -> bool {
        const SOFT_KEYWORDS: &[&str] = &[
            "yield",
            "then",
            "with",
            "do",
            "forSome",
            "given",
            "using",
            "end",
            "derives",
            "class",
            "trait",
            "type",
            "enum",
            "import",
            "export",
            "package",
            "extension",
            "implicit",
            "inline",
            "opaque",
            "override",
            "private",
            "protected",
            "final",
            "sealed",
            "abstract",
            "lazy",
        ];
        if SOFT_KEYWORDS.contains(&name) || name == "_" {
            return false;
        }
        matches!(
            self.toks.get(self.pos + 1).map(|t| &t.kind),
            Some(
                Tok::Int(_)
                    | Tok::Long(_)
                    | Tok::Float(_)
                    | Tok::Float32(_)
                    | Tok::Str(_)
                    | Tok::Char(_)
                    | Tok::InterpStr { .. }
                    | Tok::Ident(_)
                    | Tok::True
                    | Tok::False
                    | Tok::Null
                    | Tok::LParen
                    | Tok::LBrace
                    | Tok::Minus
                    | Tok::Not
                    | Tok::New
            )
        )
    }

    /// The position after `[A] =>`, the type-parameter clause of a polymorphic
    /// function literal or type, when the cursor is on one.
    fn poly_arrow(&self) -> Option<usize> {
        let mut depth = 0;
        for (i, t) in self.toks.iter().enumerate().skip(self.pos) {
            match t.kind {
                Tok::LBracket => depth += 1,
                Tok::RBracket => depth -= 1,
                Tok::Eof => return None,
                _ => {}
            }
            if depth == 0 {
                let arrow = self.toks.get(i + 1).map(|t| &t.kind);
                return matches!(arrow, Some(Tok::FatArrow)).then_some(i + 2);
            }
        }
        None
    }

    /// Whether the cursor begins a lambda: `ident =>`, a `( … ) =>` parameter
    /// list, or either after a polymorphic literal's `[A] =>`. Scans a balanced paren group to find the token after `)`.
    fn at_lambda_start(&self) -> bool {
        match self.peek() {
            Tok::LBracket => self.poly_arrow().is_some(),
            Tok::Ident(_) => self.peek_at(1).is_arrow(),
            Tok::LParen => {
                let mut depth = 0;
                let mut i = self.pos;
                while i < self.toks.len() {
                    match &self.toks[i].kind {
                        Tok::LParen => depth += 1,
                        Tok::RParen => {
                            depth -= 1;
                            if depth == 0 {
                                return self.toks.get(i + 1).is_some_and(|t| t.kind.is_arrow());
                            }
                        }
                        Tok::Eof => return false,
                        _ => {}
                    }
                    i += 1;
                }
                false
            }
            _ => false,
        }
    }

    /// Parse a function literal `params => body`. `params` is a single bare
    /// identifier or a parenthesized (optionally typed) list; `body` is a single
    /// expression or a `{ … }` block.
    fn lambda(&mut self) -> Result<Expr, String> {
        let (params, contextual) = self.lambda_params()?;
        let line = self.line();
        let body = if self.is(&Tok::LBrace) {
            self.advance();
            Expr::Block(self.block()?)
        } else if self.assignment_ahead() {
            // A lambda whose body is an assignment (`x => acc += x`) is a `Unit`
            // statement, not an expression — wrap it in a single-statement block.
            Expr::Block(vec![self.statement()?])
        } else {
            // The body is an `Expr`, so it takes a trailing ascription:
            // `x => x: Double` ascribes the body, not the whole function.
            let e = self.expression()?;
            if self.is(&Tok::Assign) {
                // `x => x.n = 9` / `i => a(i) = 0`: a selection or application
                // target, which `assignment_ahead` (names only) cannot see
                // before the target is parsed.
                let mut kind = self.finish_statement(e)?;
                expand_statement_placeholders(&mut kind);
                Expr::Block(vec![Stmt { line, kind }])
            } else {
                self.ascription_tail(e, line)?
            }
        };
        let types: Option<Vec<String>> = params.iter().map(|(_, ty)| ty.clone()).collect();
        self.literal_type = types.map(|t| format!("({})=>?", t.join(",")));
        Ok(function_literal(params, contextual, body, line))
    }

    /// Step over the `[A] =>` of a polymorphic function literal or type.
    fn skip_poly_clause(&mut self) {
        if self.is(&Tok::LBracket) {
            if let Some(next) = self.poly_arrow() {
                self.pos = next;
            }
        }
    }

    /// A function literal's parameter list, through the `=>`: a single bare
    /// identifier or a parenthesized (optionally typed) list, and whether the
    /// arrow is a context function's `?=>`.
    fn lambda_params(&mut self) -> Result<(Vec<LambdaParam>, bool), String> {
        let mut params = Vec::new();
        self.skip_poly_clause();
        if self.is(&Tok::LParen) {
            self.advance();
            self.skip_seps();
            while !self.is(&Tok::RParen) && !self.is(&Tok::Eof) {
                let name = self.ident()?;
                let ty = if self.is(&Tok::Colon) {
                    self.advance();
                    Some(self.type_ref()?)
                } else {
                    None
                };
                params.push((name, ty));
                if self.is(&Tok::Comma) {
                    self.advance();
                    self.skip_seps();
                } else {
                    break;
                }
            }
            self.eat(&Tok::RParen)?;
        } else {
            params.push((self.ident()?, None));
        }
        let contextual = matches!(self.peek(), Tok::Op(_));
        if contextual {
            self.advance();
        } else {
            self.eat(&Tok::FatArrow)?;
        }
        self.skip_seps();
        Ok((params, contextual))
    }

    fn binary(&mut self, min_bp: u8) -> Result<Expr, String> {
        let mut lhs = self.unary()?;
        loop {
            if let Some((op, bp)) = binop(self.peek()) {
                if bp < min_bp {
                    break;
                }
                // `f(xs*)` — Scala 3's spelling of the varargs spread. A `*`
                // with nothing after it before the `)` is not a product; the
                // argument list reads it (see [`Parser::spread_or`]).
                if op == BinOp::Mul && matches!(self.peek_at(1), Tok::RParen) {
                    break;
                }
                self.advance();
                // The cons operators are right-associative: `1 :: 2 :: Nil`
                // is `1 :: (2 :: Nil)`, and `0 #:: 1 #:: rest` likewise. Read
                // the other way, the HEAD of `1 #:: 2 #:: a` becomes the list
                // `1 #:: 2`.
                let rhs = if matches!(op, BinOp::Cons | BinOp::LazyCons) {
                    self.binary(bp)?
                } else {
                    self.binary(bp + 1)?
                };
                lhs = Expr::Binary {
                    op,
                    lhs: Box::new(lhs),
                    rhs: Box::new(rhs),
                };
                continue;
            }
            // `a -> b` is an ordinary symbolic operator in Scala: additive
            // precedence, left-associative, so `1 -> 2 -> 3` is `((1, 2), 3)`
            // and `a + b -> c` pairs the sum. It builds the pair directly.
            if self.is(&Tok::RArrow) && 7 >= min_bp {
                self.advance();
                let rhs = if self.at_lambda_start() {
                    self.lambda()?
                } else {
                    self.binary(8)?
                };
                lhs = Expr::Tuple(vec![lhs, rhs]);
                continue;
            }
            // A symbolic method operator (`++`, `:+`, `+:`, `--`) is an infix
            // method call. Scala takes its precedence from the first character
            // and makes it right-associative when the name ends in `:`, in which
            // case the *right* operand is the receiver (`0 +: xs` is `xs.+:(0)`).
            let sym = match self.peek() {
                Tok::Op(sym) if !is_assignment_name(sym) => Some(sym.clone()),
                t @ (Tok::Tilde | Tok::Not | Tok::At) => {
                    def_operator(t).filter(|op| self.user_operators.contains(op))
                }
                _ => None,
            };
            if let Some(sym) = sym {
                let (bp, right_assoc) = symbolic_op(&sym);
                if bp < min_bp {
                    break;
                }
                let line = self.line();
                self.advance();
                let rhs = if right_assoc {
                    self.binary(bp)?
                } else {
                    self.binary(bp + 1)?
                };
                let (recv, arg) = if right_assoc { (rhs, lhs) } else { (lhs, rhs) };
                lhs = Expr::Method {
                    recv: Box::new(recv),
                    name: sym,
                    args: vec![arg],
                    line,
                };
                continue;
            }
            break;
        }
        Ok(lhs)
    }

    fn unary(&mut self) -> Result<Expr, String> {
        match self.peek() {
            Tok::Minus => {
                self.advance();
                // Scala folds a prefix `-` into a numeric *literal*, so the
                // sign is part of the value a postfix chain then applies to:
                // `-3.abs` is `(-3).abs`, which is `3`, where `-x.abs` is
                // `-(x.abs)`. Nothing else about `-` changes.
                let negated = match self.peek().clone() {
                    Tok::Int(n) => {
                        self.advance();
                        Some(Expr::Int(n.wrapping_neg()))
                    }
                    Tok::Long(n) => {
                        self.advance();
                        Some(Expr::Long(n.wrapping_neg()))
                    }
                    Tok::Float(f) => {
                        self.advance();
                        Some(Expr::Float(-f))
                    }
                    // `-1.5f` is one `Float` literal, not a negation applied
                    // to one — the fold keeps the static type as well as the
                    // value, so the result still lowers as a `Float`.
                    Tok::Float32(f) => {
                        self.advance();
                        Some(Expr::Float32(-f))
                    }
                    _ => None,
                };
                match negated {
                    Some(lit) => self.postfix_from(lit),
                    None => Ok(Expr::Unary {
                        op: UnOp::Neg,
                        rhs: Box::new(self.unary()?),
                    }),
                }
            }
            Tok::Not => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Not,
                    rhs: Box::new(self.unary()?),
                })
            }
            // `~x` — the bitwise complement, Scala's `Int.unary_~`.
            Tok::Tilde => {
                self.advance();
                Ok(Expr::Unary {
                    op: UnOp::Complement,
                    rhs: Box::new(self.unary()?),
                })
            }
            _ => self.postfix(),
        }
    }

    /// Postfix method/field dispatch: `primary ( '.' member [ '(' args ')' ] )*`.
    /// A paren-less member (`s.length`, `n.toString`) is a zero-argument call;
    /// chains left-associatively (`s.trim.length`).
    fn postfix(&mut self) -> Result<Expr, String> {
        let e = self.primary()?;
        self.postfix_from(e)
    }

    /// The postfix chain of [`Self::postfix`], applied to an already-parsed
    /// receiver (a negated numeric literal comes in this way).
    fn postfix_from(&mut self, e: Expr) -> Result<Expr, String> {
        let mut e = e;
        // `.member` and a trailing application are ONE chain, alternating freely:
        // `"abc"(1).toUpper` applies then selects, `getFn()(arg)` applies twice.
        // Two sequential loops would stop at the first switch of kind.
        loop {
            if !self.is(&Tok::Dot) {
                // A trailing application on a value expression (`f(x)`, `xs(i)`,
                // `getFn()(arg)`, `"abc"(1)`) — Scala's `apply`.
                if self.is(&Tok::LParen) {
                    let line = self.line();
                    // `TreeSet(3, 1)(using Ordering[Int].reverse)` supplies the
                    // collection's ORDERING (its factory's `using` clause), not
                    // an `apply` argument.
                    if matches!(self.peek_at(1), Tok::Ident(w) if w == "using")
                        && ordered_literal(&e)
                    {
                        let mut args = self.arg_list()?;
                        if args.len() != 1 {
                            return Err(format!(
                                "scalars: an ordering clause takes one Ordering (line {line})"
                            ));
                        }
                        e = Expr::Call {
                            name: WITH_ORDERING.to_string(),
                            args: vec![e, args.remove(0)],
                            line,
                        };
                        continue;
                    }
                    let args = self.arg_list()?;
                    e = eta_bare_args(Expr::Method {
                        recv: Box::new(e),
                        name: "apply".to_string(),
                        args,
                        line,
                    });
                    continue;
                }
                // `use(3) { f }` — a further argument clause, written as a brace
                // group, on a plain function call. Restricted to an
                // [`Expr::Call`] receiver: that is the one shape whose parse
                // just consumed a parenthesized clause and so can still be a
                // partially-applied curried `def`. The compiler decides, from
                // the callee's declared arity, whether the clauses belong to one
                // call or are an `apply` on its result.
                if matches!(e, Expr::Call { .. }) && self.is(&Tok::LBrace) {
                    let line = self.line();
                    let arg = self.brace_arg()?;
                    e = Expr::Method {
                        recv: Box::new(e),
                        name: "apply".to_string(),
                        args: vec![arg],
                        line,
                    };
                    continue;
                }
                // `f _` / `add(10) _` — the explicit eta-expansion, written
                // AFTER a complete expression. It asks for the function the
                // expression denotes rather than its value, which is what a
                // bare `f` and an under-applied `add(10)` already mean here
                // (`Compiler::var_ref` eta-expands a `def` used as a value, and
                // `Compiler::eta_partial` an under-applied call), so the marker
                // is consumed and the expression stands.
                //
                // A LEADING `_` is a placeholder and unaffected: it starts an
                // expression rather than following one. A `_` on the next line
                // is unaffected too — newline inference puts a separator in
                // front of it, which this never looks past.
                if matches!(self.peek(), Tok::Ident(w) if w == "_")
                    && matches!(e, Expr::Call { .. } | Expr::Var(_) | Expr::Method { .. })
                {
                    self.advance();
                    continue;
                }
                break;
            }
            self.advance(); // `.`
            let line = self.line();
            // A method name is normally an identifier, but Scala's symbolic
            // operators are ordinary method names too and may be written in the
            // dotted form (`"a".*(3)`, `n.+(1)`) — the lexer hands those back as
            // operator tokens, so they are spelled out here.
            let name = match self.peek() {
                Tok::Ident(_) => self.ident()?,
                _ => match def_operator(self.peek()) {
                    Some(op) => {
                        self.advance();
                        op.to_string()
                    }
                    None => self.ident()?,
                },
            };
            // `Color.Red` / `Shape.Circle(1.0)` — an enum case, qualified by its
            // enum. The cases live in the flat type namespace, so the qualified
            // name is the bare one: a singleton read or a case-class apply.
            if let Expr::Var(q) = &e {
                if self.enums.get(q).is_some_and(|cs| cs.contains(&name)) {
                    e = if self.is(&Tok::LParen) {
                        let args = self.arg_list()?;
                        Expr::Call { name, args, line }
                    } else {
                        Expr::Var(name)
                    };
                    continue;
                }
            }
            // `.copy(field = e, …)` — a `case class` copy with named/positional
            // updates. Named args (`field =`) are not general-purpose method args
            // in this frontend, so `copy` is parsed specially.
            if name == "copy" && self.is(&Tok::LParen) {
                let mut updates = self.copy_updates()?;
                // A case class with a SECOND parameter list takes it on `copy`
                // too, positionally after the first list (`^j`).
                if self.is(&Tok::LParen) {
                    for (j, a) in self.arg_list()?.into_iter().enumerate() {
                        updates.push((Some(format!("^{j}")), a));
                    }
                }
                e = Expr::Copy {
                    recv: Box::new(e),
                    updates,
                    line,
                };
                continue;
            }
            // `x.isInstanceOf[T]` / `x.asInstanceOf[T]` — the *only* methods
            // whose type argument is load-bearing, so it is captured (as a
            // string argument) instead of skipped.
            if (name == "isInstanceOf" || name == "asInstanceOf") && self.is(&Tok::LBracket) {
                self.advance();
                let ty = self.type_ref()?;
                self.eat(&Tok::RBracket)?;
                e = Expr::Method {
                    recv: Box::new(e),
                    name,
                    args: vec![Expr::Str(ty)],
                    line,
                };
                continue;
            }
            // `Array.empty[T]` — `new Array[T](0)`, keeping the element type.
            if matches!(&e, Expr::Var(v) if v == "Array")
                && name == "empty"
                && self.is(&Tok::LBracket)
            {
                self.advance();
                let ty = self.type_ref()?;
                self.eat(&Tok::RBracket)?;
                e = Expr::Call {
                    name: NEW_ARRAY.to_string(),
                    args: vec![Expr::Int(0), Expr::Str(ty)],
                    line,
                };
                continue;
            }
            // `Array.ofDim[T](d1, d2, …)` — the element type decides the fill
            // value (`0`, `0.0`, `null`, …), so it is captured like
            // `new Array[T](n)`'s.
            if matches!(&e, Expr::Var(v) if v == "Array")
                && name == "ofDim"
                && self.is(&Tok::LBracket)
            {
                self.advance();
                let ty = self.type_ref()?;
                self.eat(&Tok::RBracket)?;
                let dims = self.arg_list()?;
                if dims.is_empty() {
                    return Err(format!(
                        "scalars: Array.ofDim needs at least one dimension (line {line})"
                    ));
                }
                e = of_dim(&dims, ty, line);
                continue;
            }
            // `List.empty[Int]` / `Option.empty[String]` — the one shape whose
            // type argument is the WHOLE of what types it, kept as a
            // [`TYPED`] wrapper so a `using` clause can be resolved against
            // `List[Int]` (`show(List.empty[Int].headOption)`).
            if name == "empty"
                && self.is(&Tok::LBracket)
                && matches!(&e, Expr::Var(v) if TYPED_EMPTY_OWNERS.contains(&v.as_str()))
            {
                let owner = match &e {
                    Expr::Var(v) => v.clone(),
                    _ => unreachable!("matched a Var above"),
                };
                self.advance();
                let mut targs = vec![self.type_ref()?];
                while self.is(&Tok::Comma) {
                    self.advance();
                    targs.push(self.type_ref()?);
                }
                self.eat(&Tok::RBracket)?;
                let call = Expr::Method {
                    recv: Box::new(e),
                    name,
                    args: Vec::new(),
                    line,
                };
                e = Expr::Call {
                    name: TYPED.to_string(),
                    args: vec![call, Expr::Str(format!("{owner}[{}]", targs.join(", ")))],
                    line,
                };
                continue;
            }
            // Optional `[T]` type arguments on a method (`xs.map[Int](f)`).
            let mutable = mutable_instance(&e, &name);
            let kept = self.instance_defs.contains(&name)
                || mutable.is_some()
                || is_plain_member(&e, &name);
            let targs = if !self.is(&Tok::LBracket) {
                Vec::new()
            } else if kept {
                self.type_args()?
            } else {
                self.numeric_type_args()
            };
            // A method may be curried (`foldLeft(z)(op)`); flatten every trailing
            // argument list into the one call. A brace group takes the place of a
            // parenthesized single argument (`xs.map { x => … }`), including the
            // trailing one of a curried call (`xs.foldLeft(0) { (a, b) => … }`).
            //
            // A `scala.collection.mutable` FACTORY is the exception: it is not
            // curried, so a second group is an `apply` on the collection it just
            // built (`mutable.ArrayBuffer(1,2,3)(1)` is the element `2`). Without
            // this the flattening would silently append the index as a fourth
            // element.
            // `scala.util.Try(e)` / `immutable.List(1)` / `scala.Some(1)` — a
            // member of a package whose contents this frontend answers under the
            // BARE name (see [`is_plain_pkg`]). The selection IS that bare
            // identifier, so it is parsed as one: that is what gets `Try` its
            // `try`/`catch` expansion and `List` its collection literal, neither
            // of which the receiver-dispatch path can produce.
            if is_plain_member(&e, &name) {
                // `immutable.Queue` is the one member of these packages whose
                // bare spelling means something else (the mutable `Queue`).
                let name = if name == "Queue"
                    && path_segments(&e).is_some_and(|s| s.last() == Some(&"immutable"))
                {
                    IMMUTABLE_QUEUE.to_string()
                } else {
                    name
                };
                e = if self.is(&Tok::LParen) {
                    let e = self.bare_application(name.clone(), line)?;
                    library_application(e, &name, targs)
                } else if name == "Try" && self.is(&Tok::LBrace) {
                    library_application(try_factory(&self.brace_arg()?, line), &name, targs)
                } else {
                    Expr::Var(name)
                };
                continue;
            }
            let factory = is_mutable_pkg(&e) && mutable_factory_name(&name);
            // `TreeSet.empty[Int](using ord)` / `mutable.PriorityQueue(1, 2)(using
            // ord)`: the `using` clause is the ordering, taken by the
            // application loop below rather than flattened into the arguments.
            let ordered = ordered_literal(&Expr::Method {
                recv: Box::new(e.clone()),
                name: name.clone(),
                args: Vec::new(),
                line,
            });
            // A library member's clauses are counted, unless the program
            // declares the name with another number of them.
            let limit = library_clauses(&name).filter(|n| {
                self.def_clauses
                    .get(&name)
                    .map_or(true, |seen| seen.iter().all(|c| c == n))
            });
            let mut clauses = 0;
            let mut args = Vec::new();
            while self.is(&Tok::LParen) && limit != Some(clauses) {
                clauses += 1;
                if ordered && matches!(self.peek_at(1), Tok::Ident(w) if w == "using") {
                    break;
                }
                let clause = self.arg_list()?;
                // `m()(x)` is `m()` applied to `x` — unless `m` is a `def`
                // declared with that empty first clause.
                let ends = clause.is_empty() && !self.empty_first_clause.contains(&name);
                args.extend(clause);
                if factory || ends {
                    break;
                }
            }
            if self.is(&Tok::LBrace) && limit != Some(clauses) {
                args.push(self.brace_arg()?);
            }
            // A member of the library types its arguments by the type arguments
            // written; one the program declares does by its signature, which
            // the compiler holds.
            let declared = self.def_clauses.contains_key(&name);
            if mutable.is_some() && !targs.is_empty() {
                let targs: Vec<&str> = targs.iter().map(String::as_str).collect();
                args = expect_elements(args, &targs);
            } else if !kept && !declared {
                args = library_args(&name, &targs, args);
            }
            // `Using.resource(res)(f)` — the `Using` desugar without the `Try`.
            if matches!(&e, Expr::Var(u) if u == "Using") && self.using_in_scope() {
                match (name.as_str(), args.len()) {
                    ("resource", 2) => {
                        self.usings += 1;
                        let binder = format!("_$using{}", self.usings);
                        let f = args.pop().expect("two arguments");
                        let res = args.pop().expect("two arguments");
                        e = using_expr(res, f, binder, false, line)?;
                        continue;
                    }
                    // `Using.resources(r1, …, rn)(f)` — the library's nested
                    // `resource` calls: each later resource is acquired inside
                    // the earlier ones' bodies and released first.
                    ("resources", 3..=5) => {
                        self.usings += 1;
                        let tag = self.usings;
                        let f = args.pop().expect("a body");
                        let fname = format!("_$using{tag}_body");
                        let vars: Vec<String> = (0..args.len())
                            .map(|i| format!("_$using{tag}_x{i}"))
                            .collect();
                        let mut body = Expr::Method {
                            recv: Box::new(Expr::Var(fname.clone())),
                            name: "apply".to_string(),
                            args: vars.iter().cloned().map(Expr::Var).collect(),
                            line,
                        };
                        for (i, res) in args.drain(..).enumerate().rev() {
                            let lambda = Expr::Lambda {
                                params: vec![vars[i].clone()],
                                body: Box::new(body),
                                partial: false,
                            };
                            body =
                                using_expr(res, lambda, format!("_$using{tag}_{i}"), false, line)?;
                        }
                        e = Expr::Block(vec![
                            binder_stmt(&fname, f, line),
                            Stmt {
                                line,
                                kind: StmtKind::Expr(body),
                            },
                        ]);
                        continue;
                    }
                    ("Manager", 1) => {
                        self.usings += 1;
                        let binder = format!("_$using{}", self.usings);
                        let op = args.pop().expect("one argument");
                        e = using_manager_expr(op, binder, line)?;
                        continue;
                    }
                    ("Manager", _) => {
                        return Err(format!("scalars: Using.Manager(op) expected (line {line})"))
                    }
                    _ => {}
                }
            }
            e = eta_bare_args(Expr::Method {
                recv: Box::new(e),
                name,
                args,
                line,
            });
            if !targs.is_empty() {
                e = match mutable {
                    // An ordering clause is read off the bare construction.
                    Some(_) if !matches!(e, Expr::Method { .. }) || ordered => e,
                    Some(owner) => Expr::Call {
                        name: TYPED.to_string(),
                        args: vec![e, Expr::Str(format!("{owner}[{}]", targs.join(", ")))],
                        line,
                    },
                    None if !kept && !declared => e,
                    None if self.at_clause() => e,
                    None => type_applied(e, targs, line),
                };
            }
        }
        Ok(e)
    }

    /// Whether a further argument clause follows.
    fn at_clause(&self) -> bool {
        self.is(&Tok::LParen) || self.is(&Tok::LBrace)
    }

    /// The expression a bare identifier immediately applied to an argument list
    /// denotes. Cursor is on the `(`.
    ///
    /// Factored out of `primary`'s identifier arm so that a PACKAGE-QUALIFIED
    /// spelling of the same name reaches the same construction:
    /// `scala.util.Try(e)` has to become the `try`/`catch` expansion that a bare
    /// `Try(e)` becomes, and `scala.collection.immutable.List(1)` the same
    /// literal a bare `List(1)` becomes. Before this existed the qualified forms
    /// fell through to receiver dispatch on a package path that is not a value,
    /// and reported `value util is not a member of Null`.
    fn bare_application(&mut self, name: String, line: u32) -> Result<Expr, String> {
        // `List(...)` / `Map(...)` / `Array(...)` collection literals.
        // A name an `import` selector bound to a
        // `scala.collection.mutable` factory means THAT factory,
        // even when the same name also denotes an immutable one:
        // `import scala.collection.mutable.Set` makes a bare
        // `Set(1, 2)` the mutable set. An explicit import outranks
        // the default scope in Scala, and this is the one place the
        // two disagree about a name.
        if let Some(ctor) = self.imported_mutable_ctor(&name) {
            let elems = self.arg_list()?;
            return Ok(eta_bare_args(Expr::Collection {
                ctor,
                elems,
                targs: Vec::new(),
            }));
        }
        if name == IMMUTABLE_QUEUE {
            let elems = self.arg_list()?;
            return Ok(eta_bare_args(Expr::Collection {
                ctor: name,
                elems,
                targs: Vec::new(),
            }));
        }
        // `ListBuffer`/`ArrayBuffer`/`Buffer` are the mutable names
        // that can only mean the mutable collection, so they work
        // unqualified. A bare `Set`/`Map` with no import naming the
        // mutable one stays immutable, as in Scala.
        if matches!(
            name.as_str(),
            "List"
                | "Map"
                | "Array"
                | "Seq"
                | "Iterable"
                | "Vector"
                | "Set"
                | "IndexedSeq"
                | "Iterator"
        ) {
            let elems = self.arg_list()?;
            return Ok(eta_bare_args(Expr::Collection {
                ctor: name,
                elems,
                targs: Vec::new(),
            }));
        }
        // `Try(e)` — `scala.util.Try`'s factory. Desugared HERE,
        // not in the compiler, because the expansion introduces a
        // `catch` binder and only the AST that `crate::resolve`
        // still sees can have a frame slot allocated for it. A
        // compiler-side expansion ran after resolve, so the binder
        // was unbound and the `catch` silently failed to catch.
        if name == "Try" {
            let args = self.arg_list()?;
            if let [body] = args.as_slice() {
                return Ok(try_factory(body, line));
            }
            return Ok(eta_bare_args(Expr::Call { name, args, line }));
        }
        // `Using(res)(f)` — `scala.util.Using`, desugared here for the same
        // reason as `Try`: its resource binder needs a frame slot.
        if name == "Using" && self.using_in_scope() {
            let mut args = self.arg_list()?;
            let f = if self.is(&Tok::LParen) {
                let mut fs = self.arg_list()?;
                (fs.len() == 1).then(|| fs.remove(0))
            } else if self.is(&Tok::LBrace) {
                Some(self.brace_arg()?)
            } else {
                None
            };
            let (Some(f), 1) = (f, args.len()) else {
                return Err(format!(
                    "scalars: Using(resource)(f) expected (line {line})"
                ));
            };
            self.usings += 1;
            let binder = format!("_$using{}", self.usings);
            return using_expr(args.remove(0), f, binder, true, line);
        }
        if let Some(ctor) = mutable_buffer_ctor(&name) {
            let elems = self.arg_list()?;
            return Ok(eta_bare_args(Expr::Collection {
                targs: Vec::new(),
                ctor: ctor.to_string(),
                elems,
            }));
        }
        // `TreeSet(…)` / `TreeMap(…)`, and the `SortedSet` / `SortedMap` factories
        // that build them.
        if let Some(ctor) = sorted_ctor(&name) {
            let elems = self.arg_list()?;
            return Ok(eta_bare_args(Expr::Collection {
                targs: Vec::new(),
                ctor: ctor.to_string(),
                elems,
            }));
        }
        self.call(name, line)
    }

    fn at_extension(&self) -> bool {
        matches!(self.peek(), Tok::Ident(w) if w == "extension")
            && matches!(self.peek_at(1), Tok::LParen | Tok::LBracket)
    }

    /// Whether the cursor is on a token that can only begin a top-level
    /// declaration: `case` (of `case class`/`case object`), `object`, the
    /// `class`/`trait` soft keywords, or the `def`/`val`/`var` of a Scala 3
    /// top-level definition.
    /// Whether the cursor is on a declaration introduced by a SOFT keyword —
    /// `given`, `extension`, `implicit def`, `implicit val`/`var`. The lexer
    /// hands all four back as ordinary identifiers, so the top-level loop cannot
    /// tell them from the modifiers it skips without asking; see its call site.
    fn at_soft_declaration_start(&self) -> bool {
        match self.peek() {
            Tok::Ident(w) if w == "given" => self.starts_given(),
            Tok::Ident(_) if self.at_extension() => true,
            Tok::Ident(w) if w == "implicit" => {
                matches!(self.peek_at(1), Tok::Def | Tok::Val | Tok::Var)
            }
            _ => false,
        }
    }

    fn at_declaration_start(&self) -> bool {
        self.is(&Tok::Object)
            || self.is(&Tok::Case)
            || self.is(&Tok::Def)
            || self.is(&Tok::Val)
            || self.is(&Tok::Var)
            || matches!(self.peek(), Tok::Ident(w) if w == "class" || w == "trait")
    }

    /// A `{ … }` group standing in for a method's single argument: either the
    /// pattern-matching anonymous function `{ case … }` or a block whose value is
    /// the argument — most often a function literal (`{ x => x + 1 }`).
    fn brace_arg(&mut self) -> Result<Expr, String> {
        if self.at_case_block() {
            return self.case_lambda();
        }
        self.eat(&Tok::LBrace)?;
        self.skip_seps();
        if self.at_lambda_start() {
            // `{ x => s1; s2 }` — the arrow's body is the rest of the brace group,
            // which may be several statements, so it is read as a block.
            let (params, contextual) = self.lambda_params()?;
            let line = self.line();
            let body = Expr::Block(self.block()?);
            return Ok(function_literal(params, contextual, body, line));
        }
        Ok(Expr::Block(self.block()?))
    }

    /// Parse a `.copy(...)` update list (cursor on `(`): comma-separated
    /// `field = expr` (named) or bare `expr` (positional) updates.
    fn copy_updates(&mut self) -> Result<Vec<(Option<String>, Expr)>, String> {
        self.eat(&Tok::LParen)?;
        let mut updates = Vec::new();
        if !self.is(&Tok::RParen) {
            loop {
                // A named update is `ident =` (a single `=`, not `==`).
                let named = if let Tok::Ident(fname) = self.peek().clone() {
                    if matches!(self.toks[self.pos + 1].kind, Tok::Assign) {
                        self.advance(); // field
                        self.advance(); // =
                        Some(fname)
                    } else {
                        None
                    }
                } else {
                    None
                };
                let value = self.expression()?;
                updates.push((named, value));
                if self.is(&Tok::Comma) {
                    self.advance();
                    self.skip_seps();
                } else {
                    break;
                }
            }
        }
        self.eat(&Tok::RParen)?;
        Ok(updates)
    }

    fn primary(&mut self) -> Result<Expr, String> {
        match self.peek().clone() {
            Tok::Int(n) => {
                self.advance();
                Ok(Expr::Int(n))
            }
            Tok::Long(n) => {
                self.advance();
                Ok(Expr::Long(n))
            }
            Tok::Float(f) => {
                self.advance();
                Ok(Expr::Float(f))
            }
            Tok::Float32(f) => {
                self.advance();
                Ok(Expr::Float32(f))
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Expr::Str(s))
            }
            Tok::Char(c) => {
                self.advance();
                Ok(Expr::Char(c))
            }
            Tok::True => {
                self.advance();
                Ok(Expr::Bool(true))
            }
            Tok::False => {
                self.advance();
                Ok(Expr::Bool(false))
            }
            Tok::Null => {
                self.advance();
                Ok(Expr::Null)
            }
            // A brace block in value position: `val q = { s1; s2; last }`. Its
            // value is the last statement's (Scala's block expression). A block
            // made only of `case` arms is instead a pattern-matching anonymous
            // function (`xs.map { case (k, v) => k + v }`).
            Tok::LBrace => {
                if self.at_case_block() {
                    return self.case_lambda();
                }
                self.advance();
                Ok(Expr::Block(self.block()?))
            }
            // `new Class(args)` — construct a host-heap instance.
            Tok::New => self.new_expr(),
            // `if` in expression position: `val r = if (c) a else b`.
            Tok::If => self.if_expr(),
            // `for (...) yield …` / `for (...) …` in expression position.
            Tok::For => self.for_comprehension(),
            // `try`/`throw` are expressions in Scala (a `try` has a value; a
            // `throw` has type `Nothing`), so they are primaries.
            Tok::Try => self.try_expr(),
            Tok::Throw => {
                let line = self.line();
                self.advance();
                Ok(Expr::Throw {
                    value: Box::new(self.expression()?),
                    line,
                })
            }
            // `return` is an EXPRESSION in Scala (of type `Nothing`), so it is
            // legal wherever a value is — most often a brace-less lambda body,
            // `xs.foreach(x => if (p(x)) return x)`. A one-statement block is the
            // exact lowering: the statement runs, and the block's `Unit` stands
            // in for the value `return` never actually produces.
            Tok::Return => {
                let line = self.line();
                let kind = self.return_stmt()?;
                Ok(Expr::Block(vec![Stmt { line, kind }]))
            }
            // An interpolated string `s"…"` / `f"…"` / `raw"…"` desugars to a
            // concatenation of its literal parts and (formatted) splices.
            Tok::InterpStr {
                raw,
                is_f,
                parts,
                exprs,
                fmts,
                custom,
            } => {
                let line = self.line();
                self.advance();
                // `id"a${x}b"` is `StringContext("a", "b").id(x)`.
                if let Some(id) = custom {
                    let args = exprs
                        .iter()
                        .map(|e| parse_fragment(e, &self.enums))
                        .collect::<Result<Vec<_>, _>>()?;
                    return Ok(Expr::Method {
                        recv: Box::new(Expr::Call {
                            name: "StringContext".to_string(),
                            args: parts.into_iter().map(Expr::Str).collect(),
                            line,
                        }),
                        name: id,
                        args,
                        line,
                    });
                }
                self.build_interp(raw, is_f, &parts, &exprs, &fmts)
            }
            // `( e )` grouping, `( e: T )` ascription, the unit literal `()`, or a
            // tuple literal `(a, b, …)`. A `( … ) =>` lambda is caught earlier in
            // `expression`.
            Tok::LParen => {
                self.advance();
                self.skip_seps();
                // `()` — the unit literal. Scala's `Unit` value prints `()`, which
                // is exactly what an empty tuple renders as, so it lowers to one
                // (`HeapVal::Tuple(vec![])`) rather than to a bespoke value: the
                // representation is structural, so `() == ()` and `().toString`
                // both answer what Scala answers.
                if self.is(&Tok::RParen) {
                    self.advance();
                    return Ok(Expr::Tuple(Vec::new()));
                }
                // Parentheses delimit an `_` placeholder.s scope, so `(_ * 2)` is
                // the function `x => x * 2` wherever it appears — including as the
                // right operand of an infix call (`xs map (_ * 2)`).
                let mut elems = vec![self.ascribed()?];
                while self.is(&Tok::Comma) {
                    self.advance();
                    self.skip_seps();
                    elems.push(self.ascribed()?);
                }
                self.eat(&Tok::RParen)?;
                if elems.len() == 1 {
                    Ok(elems.pop().unwrap())
                } else {
                    Ok(Expr::Tuple(elems))
                }
            }
            Tok::Ident(name) => {
                let next = self.toks.get(self.pos + 1).map(|t| &t.kind);
                // A bare `_` is an argument placeholder (rewritten to a lambda by
                // `wrap_placeholders` at the enclosing argument boundary). A `(`
                // after it is an APPLICATION of the placeholder — `xs.map(_(0))`
                // is `xs.map(x => x(0))` — which `postfix` builds as an `apply`
                // on this node; it is never a call to a function named `_`.
                if name == "_" {
                    self.advance();
                    return Ok(Expr::Placeholder);
                }
                // `println(...)` / `print(...)`, or bare `println` as a function
                // value (eta-expansion to `x => println(x)`, for `xs.foreach(println)`).
                if name == "println" || name == "print" {
                    let newline = name == "println";
                    if matches!(next, Some(Tok::LParen)) {
                        return self.print_call(newline);
                    }
                    self.advance();
                    return Ok(Expr::Lambda {
                        params: vec!["$eta".to_string()],
                        body: Box::new(Expr::Println {
                            newline,
                            arg: Some(Box::new(Expr::Var("$eta".to_string()))),
                        }),
                        partial: false,
                    });
                }
                // `printf(fmt, args…)` is `Predef.printf`, which is defined as
                // `Console.print(fmt.format(args: _*))` — so it lowers to exactly
                // that, and shares `format`'s conversions and errors.
                if name == "printf" && matches!(next, Some(Tok::LParen)) {
                    let line = self.line();
                    self.advance(); // printf
                    let mut args = self.arg_list()?;
                    if args.is_empty() {
                        return Err(format!(
                            "scalars: missing argument for parameter text of method printf (line {line})"
                        ));
                    }
                    let fmt = args.remove(0);
                    return Ok(Expr::Println {
                        newline: false,
                        arg: Some(Box::new(Expr::Method {
                            recv: Box::new(fmt),
                            name: "format".to_string(),
                            args,
                            line,
                        })),
                    });
                }
                // `scala.util.control.Breaks`. Scala ships `break`/`breakable` as
                // ordinary methods, but they are the language's only loop-exit
                // idiom, so they are recognized here rather than left to the
                // generic call path: `breakable { … }` is a block-argument
                // application, a shape this frontend does not otherwise parse.
                //
                // The desugar is exactly the library's own implementation —
                // `break()` raises a `BreakControl` and `breakable` catches it —
                // so `finally` blocks between the two still run, a `break` from
                // inside a nested `def` still unwinds to the enclosing
                // `breakable`, and an intervening `catch { case e: Exception }`
                // still lets it through.
                // `scala.util.boundary`: `boundary { … }` with `break(v)` (or
                // `boundary.break(v)`) inside it. See [`Self::boundary_block`].
                // The spelled-out path names the same object whatever is
                // imported: `scala.util.boundary { … }` and
                // `scala.util.boundary.break(v)` (or `util.…`, `scala._` being
                // in scope). The prefix is consumed only when what follows it
                // is one of the two shapes below.
                if let Some(skip) = self.qualified_boundary_prefix() {
                    let opens = self.at_boundary_block(skip);
                    let breaks = matches!(self.peek_at(skip + 1), Tok::Dot)
                        && matches!(self.peek_at(skip + 2), Tok::Ident(w) if w == "break");
                    if opens || breaks {
                        for _ in 0..skip {
                            self.advance();
                        }
                        if opens {
                            return self.boundary_block();
                        }
                        self.advance(); // boundary
                        self.advance(); // .
                        return self.boundary_break();
                    }
                }
                if name == "boundary" && self.boundary_imported() {
                    if self.at_boundary_block(0) {
                        return self.boundary_block();
                    }
                    if matches!(next, Some(Tok::Dot))
                        && matches!(self.peek_at(2), Tok::Ident(w) if w == "break")
                    {
                        self.advance(); // boundary
                        self.advance(); // .
                        return self.boundary_break();
                    }
                }
                if name == "break"
                    && !matches!(next, Some(Tok::Dot))
                    && (self.import_names("break", &["boundary", "break"])
                        || self
                            .wildcards
                            .iter()
                            .any(|w| w.ends_with(&["boundary".to_string()])))
                {
                    return self.boundary_break();
                }
                if name == "breakable" && matches!(next, Some(Tok::LBrace)) {
                    self.advance(); // breakable
                    self.advance(); // {
                    let body = self.block()?;
                    return Ok(Expr::Try {
                        body,
                        catches: vec![MatchArm {
                            pat: Pattern::Typed {
                                name: "_".to_string(),
                                ty: "BreakControl".to_string(),
                            },
                            guard: None,
                            body: Vec::new(),
                        }],
                        finalizer: None,
                    });
                }
                // Predef `require` / `assert` / `assume`, desugared to the `if`
                // + `throw` they are defined as.
                //
                // Desugared rather than lowered to a builtin because the message
                // parameter is BY-NAME (`message: => Any`): Scala does not
                // evaluate it when the condition holds, so
                // `require(true, {println("x"); "m"})` prints nothing. A builtin
                // taking two evaluated arguments could not express that. The `if`
                // form gets it for free.
                //
                // Prefixes and exception classes verified against Scala 3.8.4 on
                // JDK 26.0.2: `require` raises `IllegalArgumentException` with
                // `requirement failed`, `assert` an `AssertionError` with
                // `assertion failed`, `assume` an `AssertionError` with
                // `assumption failed`; a message is appended after `": "`.
                if matches!(name.as_str(), "require" | "assert" | "assume")
                    && matches!(next, Some(Tok::LParen))
                {
                    let line = self.line();
                    self.advance(); // require/assert/assume
                    let args = self.arg_list()?;
                    if args.len() == 1 || args.len() == 2 {
                        let (exc, prefix) = match name.as_str() {
                            "require" => ("IllegalArgumentException", "requirement failed"),
                            "assert" => ("AssertionError", "assertion failed"),
                            _ => ("AssertionError", "assumption failed"),
                        };
                        let mut args = args;
                        let cond = args.remove(0);
                        let msg = match args.pop() {
                            // `prefix + ": " + message`, so a non-`String`
                            // message stringifies the way Scala's does.
                            Some(m) => Expr::Binary {
                                op: BinOp::Add,
                                lhs: Box::new(Expr::Str(format!("{prefix}: "))),
                                rhs: Box::new(m),
                            },
                            None => Expr::Str(prefix.to_string()),
                        };
                        return Ok(Expr::If {
                            cond: Box::new(Expr::Unary {
                                op: UnOp::Not,
                                rhs: Box::new(cond),
                            }),
                            then: Box::new(Expr::Throw {
                                value: Box::new(Expr::New {
                                    name: exc.to_string(),
                                    args: vec![msg],
                                    line,
                                }),
                                line,
                            }),
                            els: None,
                        });
                    }
                    return Err(format!(
                        "scalars: `{name}` takes a condition and an optional message, \
                         found {} arguments (line {line})",
                        args.len()
                    ));
                }
                // `???` is `Predef.???`: `throw new NotImplementedError`, whose
                // message is "an implementation is missing". Typed `Nothing`,
                // so it stands in for a value of any type.
                if name == "???" {
                    let line = self.line();
                    self.advance();
                    return Ok(Expr::Throw {
                        value: Box::new(Expr::New {
                            name: "NotImplementedError".to_string(),
                            args: vec![Expr::Str("an implementation is missing".to_string())],
                            line,
                        }),
                        line,
                    });
                }
                // `break` and `break()` are the same expression; Scala types it
                // `Nothing`, so it is legal in operand position.
                if name == "break" && !matches!(next, Some(Tok::Dot)) {
                    let line = self.line();
                    self.advance();
                    if self.is(&Tok::LParen) {
                        self.advance();
                        self.eat(&Tok::RParen)?;
                    }
                    return Ok(Expr::Throw {
                        value: Box::new(Expr::New {
                            name: "BreakControl".to_string(),
                            args: Vec::new(),
                            line,
                        }),
                        line,
                    });
                }
                let line = self.line();
                self.advance();
                // `import scala.collection.immutable.Queue` makes a bare `Queue`
                // the persistent one (unqualified, it is the mutable one).
                let name = if name == "Queue" && self.immutable_queue_imported() {
                    IMMUTABLE_QUEUE.to_string()
                } else {
                    name
                };
                // `summon[T]` — the one place a type application is not erased,
                // because the type IS the argument: it names which given to
                // fetch from the implicit scope.
                // `implicitly[T]` is Predef's spelling of the same fetch.
                if (name == "summon" || name == "implicitly") && self.is(&Tok::LBracket) {
                    self.advance();
                    let ty = self.type_ref()?;
                    self.eat(&Tok::RBracket)?;
                    return self.postfix_from(Expr::Call {
                        name: SUMMON.to_string(),
                        args: vec![Expr::Str(ty)],
                        line,
                    });
                }
                // `classOf[T]` — likewise: the type is the operand.
                if name == "classOf" && self.is(&Tok::LBracket) {
                    self.advance();
                    let ty = self.type_ref()?;
                    self.eat(&Tok::RBracket)?;
                    return self.postfix_from(Expr::Call {
                        name: CLASSOF.to_string(),
                        args: vec![Expr::Str(ty)],
                        line,
                    });
                }
                // `Array[T]()` — an EMPTY array, whose element type is the only thing
                // that says what it is (`String.valueOf(Array[Char]())` is `""`). It
                // is `new Array[T](0)`, which keeps the type.
                if name == "Array" && self.is(&Tok::LBracket) {
                    let save = self.pos;
                    self.advance();
                    let ty = self.type_ref()?;
                    self.eat(&Tok::RBracket)?;
                    if self.is(&Tok::LParen) && matches!(self.peek_at(1), Tok::RParen) {
                        self.advance();
                        self.advance();
                        return self.postfix_from(Expr::Call {
                            name: NEW_ARRAY.to_string(),
                            args: vec![Expr::Int(0), Expr::Str(ty)],
                            line,
                        });
                    }
                    self.pos = save;
                }
                // `super[T]` — a STATIC super reference naming the parent `T`
                // whose member is called, kept as the receiver `super[T]`.
                if name == "super" && self.is(&Tok::LBracket) {
                    self.advance();
                    let ty = self.type_ref()?;
                    self.eat(&Tok::RBracket)?;
                    return self.postfix_from(Expr::Var(format!("super[{ty}]")));
                }
                // Explicit type arguments on a bare name — `List[Int](…)`,
                // `Array[AnyRef](…)`, `Ordering[Int]`, `foo[T](…)`. A collection
                // literal keeps them (`Expr::Collection::targs`), and so does
                // `Ordering[T]` (a [`TYPED`] instance, which tells it from the
                // companion); anywhere else they are a typing concern only.
                let targs = if self.is(&Tok::LBracket) {
                    self.type_args()?
                } else {
                    Vec::new()
                };
                let selects = !targs.is_empty() && self.instance_defs.contains(&name);
                let numeric = targs.iter().any(|t| is_numeric(t));
                let declared =
                    self.def_clauses.contains_key(&name) || self.declared_types.contains(&name);
                if self.is(&Tok::LParen) {
                    let e = self.bare_application(name.clone(), line)?;
                    if !declared && !matches!(e, Expr::Call { .. }) || is_wrapper(&name) {
                        return Ok(library_application(e, &name, targs));
                    }
                    if numeric && !selects {
                        let e = self.further_clauses(e, &name)?;
                        return Ok(type_applied(e, targs, line));
                    }
                    // A further argument clause still to come leaves the call as
                    // it is: the clauses are joined on the bare call.
                    return Ok(match selects && !self.at_clause() {
                        true => type_applied(e, targs, line),
                        false => e,
                    });
                }
                if selects && !self.is(&Tok::LBrace) {
                    return Ok(type_applied(Expr::Var(name), targs, line));
                }
                // `Numeric[T]` / `Integral[T]` / `Fractional[T]` — the companion's
                // `apply`, which is `implicitly`.
                if matches!(name.as_str(), "Numeric" | "Integral" | "Fractional")
                    && targs.len() == 1
                {
                    let ty = format!("{name}[{}]", targs[0]);
                    return self.postfix_from(Expr::Call {
                        name: SUMMON.to_string(),
                        args: vec![Expr::Str(ty)],
                        line,
                    });
                }
                if name == "Ordering" && !targs.is_empty() {
                    let ty = format!("Ordering[{}]", targs.join(", "));
                    return self.postfix_from(Expr::Call {
                        name: TYPED.to_string(),
                        args: vec![Expr::Var(name), Expr::Str(ty)],
                        line,
                    });
                }
                // `once { … }` — a brace group standing in for a plain call's
                // single parenthesized argument, the same substitution
                // `postfix_from` already makes on a method (`xs.map { … }`).
                // The `{` must be on this line: an inferred `Newline` separator
                // sits between a bare name and a block that merely FOLLOWS it,
                // so a statement `foo` and a following `{ … }` block stay two
                // statements.
                if self.is(&Tok::LBrace) {
                    let arg = self.brace_arg()?;
                    // `Try { … }` is the factory too (see `bare_application`).
                    if name == "Try" {
                        return Ok(library_application(try_factory(&arg, line), &name, targs));
                    }
                    return Ok(Expr::Call {
                        name,
                        args: vec![arg],
                        line,
                    });
                }
                Ok(Expr::Var(name))
            }
            other => Err(format!(
                "scalars: unexpected token {other} in expression on line {}",
                self.line()
            )),
        }
    }

    /// One parenthesized element: an expression, optionally with a *type
    /// ascription* (`e: T`). Scala's ascription tells the typer which type to
    /// use (see [`Self::ascription_tail`]).
    fn ascribed(&mut self) -> Result<Expr, String> {
        let line = self.line();
        // A group that is nothing BUT a placeholder does not become a function
        // here. `(_: Int) + 1` is Scala's TYPED placeholder — the parentheses
        // carry the ascription, not the function boundary, so the expansion
        // belongs to the enclosing expression and the whole thing is
        // `x => x + 1`. Wrapping at the parenthesis instead made it the identity
        // function and then added `1` to it. A bare `(_)` therefore stays a
        // placeholder and, if nothing encloses it, is rejected — which is what
        // Scala 3 does with it ("Unbound placeholder parameter").
        let e = wrap_arg_placeholders(self.expression()?);
        self.ascription_tail(e, line)
    }

    /// The trailing `: T` of a type ascription, applied to an already-parsed
    /// expression.
    ///
    /// Scala's grammar is `Expr1 ::= PostfixExpr Ascription`, so an ascription
    /// is legal wherever an expression is — an argument (`f(xs: Seq[Int])`), a
    /// `val` initializer (`val n = 3: Long`), a `println` operand — and NOT only
    /// inside parentheses. Every one of those sites shares this tail, so the
    /// parenthesized form and the bare form cannot drift apart.
    ///
    /// The annotation is the type the expression is expected to have, which
    /// [`expect`] pushes into it: `3: Double` is `3.0`, and `2147483647: Long`
    /// a `Long`, whose arithmetic does not wrap.
    fn ascription_tail(&mut self, e: Expr, line: u32) -> Result<Expr, String> {
        if !self.is(&Tok::Colon) {
            return Ok(e);
        }
        self.advance();
        // An annotation ascription — `e: @unchecked`, `e: @nowarn("…")` —
        // silences a checker and changes nothing at runtime.
        if self.is(&Tok::At) {
            self.skip_annotations();
            return Ok(e);
        }
        let ty = self.type_ref()?;
        Ok(match ty.as_str() {
            // A widening to `Any` keeps an integer's box (see
            // `Compiler::widened_to_any`).
            "AnyRef" | "Object" => Expr::Call {
                name: ANY_WIDEN.to_string(),
                args: vec![e],
                line,
            },
            // An empty or one-sided value says nothing of its type arguments, so
            // the ascription is what an implicit is resolved against.
            _ if ty.contains('[') && undertyped(&e) => Expr::Call {
                name: TYPED.to_string(),
                args: vec![expect(e, &ty), Expr::Str(ty)],
                line,
            },
            _ => expect(e, &ty),
        })
    }

    /// Parse a named call `name(arg, arg, …)` — the cursor is on the `(` and
    /// `name`/`line` are already consumed. Resolved in the compiler: either the
    /// `__rust_compile` FFI-block builtin or a call to an FFI-exported bareword.
    fn call(&mut self, name: String, line: u32) -> Result<Expr, String> {
        let args = self.arg_list()?;
        Ok(eta_bare_args(Expr::Call { name, args, line }))
    }

    /// `new Class[Types](args)` — construct a host-heap instance (the cursor is
    /// on `new`). Type arguments are consumed and ignored; the argument list is
    /// optional (`new Empty`).
    fn new_expr(&mut self) -> Result<Expr, String> {
        self.eat(&Tok::New)?;
        let line = self.line();
        // `new { … }` — an instance of `AnyRef` with members of its own.
        if self.is(&Tok::LBrace) {
            return self.anonymous_class(Vec::new(), Vec::new(), line);
        }
        let mut name = self.ident()?;
        // A package-qualified `new scala.collection.mutable.ListBuffer[Int]`:
        // consume the prefix and keep the type's own name. Only a prefix this
        // frontend recognizes is accepted, so an unknown one still fails on the
        // type rather than silently dropping the qualification.
        let mut mutable_qualified = false;
        while self.is(&Tok::Dot) && MUTABLE_PREFIXES.contains(&name.as_str()) {
            mutable_qualified = true;
            self.advance();
            name = self.ident()?;
        }
        // `new java.util.Random(…)` / `new scala.util.Random(…)`: the JDK and
        // `scala.util` package prefixes name where the type lives, nothing more.
        let mut package = Vec::new();
        while self.is(&Tok::Dot) && matches!(name.as_str(), "java" | "util" | "lang") {
            self.advance();
            package.push(std::mem::replace(&mut name, self.ident()?));
        }
        // A `java.util` collection class — named in full, or imported — is the
        // JDK's, never the Scala collection of the same simple name.
        let java_util = package == ["java", "util"]
            || (package.is_empty()
                && self
                    .imports
                    .get(&name)
                    .is_some_and(|p| p.len() == 3 && p[0] == "java" && p[1] == "util"));
        // `new outer.Inner(…)` — the instance the inner class is built on.
        let mut outer = None;
        while self.is(&Tok::Dot) && package.is_empty() && !name.contains('.') {
            let is_value = name.chars().next().is_some_and(char::is_lowercase);
            if !is_value || !matches!(self.peek_at(1), Tok::Ident(_)) {
                break;
            }
            self.advance();
            let next = self.ident()?;
            let from = std::mem::replace(&mut name, next);
            outer = Some(match outer {
                None => Expr::Var(from),
                Some(path) => Expr::Method {
                    recv: Box::new(path),
                    name: from,
                    args: Vec::new(),
                    line,
                },
            });
        }
        // `new Outer.Inner(…)` — a type declared inside an `object`/`class`
        // lives in the one flat type namespace, so the qualifier names where it
        // was written and nothing else.
        while self.is(&Tok::Dot)
            && name.chars().next().is_some_and(char::is_uppercase)
            && matches!(self.peek_at(1), Tok::Ident(n) if n.chars().next().is_some_and(char::is_uppercase))
        {
            self.advance();
            name = self.ident()?;
        }
        // `new Array[T](n)` is the one `new` whose type argument is
        // load-bearing: it picks the zero value the array is filled with.
        let mut elem_ty = None;
        let mut targs = Vec::new();
        if self.is(&Tok::LBracket) {
            if name == "Array" {
                self.advance();
                elem_ty = Some(self.type_ref()?);
                self.eat(&Tok::RBracket)?;
            } else {
                targs = self.numeric_type_args();
            }
        }
        let mut args = if self.is(&Tok::LParen) {
            self.arg_list()?
        } else {
            Vec::new()
        };
        if let Some(path) = outer {
            args.push(Expr::NamedArg {
                name: crate::scoping::OUTER_ARG.to_string(),
                value: Box::new(path),
            });
        }
        if let Some(ty) = elem_ty {
            args.push(Expr::Str(ty));
            return Ok(Expr::Call {
                name: NEW_ARRAY.to_string(),
                args,
                line,
            });
        }
        // `new java.lang.StringBuilder(…)` — the JDK builder, whose `reverse`
        // reverses IN PLACE where Scala's answers a new one.
        if package == ["java", "lang"] && name == "StringBuilder" {
            args.insert(0, Expr::Str("java.lang.StringBuilder".to_string()));
            return Ok(Expr::Call {
                name: JAVA_NEW.to_string(),
                args,
                line,
            });
        }
        if java_util && JAVA_UTIL_CLASSES.contains(&name.as_str()) {
            args.insert(0, Expr::Str(name));
            return Ok(Expr::Call {
                name: JAVA_NEW.to_string(),
                args,
                line,
            });
        }
        // `new ListBuffer[Int]()` builds the same empty buffer the factory does.
        // `new mutable.HashSet[Int]` likewise, but only when qualified — a bare
        // `new Set` is not a Scala constructor and stays an error.
        let ctor = match name.as_str() {
            "Set" | "HashSet" if mutable_qualified => Some("mutable.Set"),
            "Map" | "HashMap" if mutable_qualified => Some("mutable.Map"),
            other => mutable_buffer_ctor(other),
        };
        if let Some(ctor) = ctor {
            return Ok(Expr::Collection {
                targs: Vec::new(),
                ctor: ctor.to_string(),
                elems: args,
            });
        }
        let mixes_in = matches!(self.peek(), Tok::Ident(w) if w == "with");
        if mixes_in || self.is(&Tok::LBrace) {
            return self.anonymous_class(vec![name], args, line);
        }
        let e = eta_bare_args(Expr::New { name, args, line });
        Ok(match targs.is_empty() {
            true => e,
            false => type_applied(e, targs, line),
        })
    }

    /// `new C(args) with M1 with M2 { body }` — an instance of an ANONYMOUS
    /// class, declared here as `class $anonN($a0, …) extends C($a0, …) with M1
    /// with M2 { body }` and constructed with `args`. The constructor arguments
    /// travel as parameters because they are evaluated where the `new` is
    /// written, not in the class.
    ///
    /// What the body reads of the locals around it is captured (see
    /// [`crate::scoping`]).
    fn anonymous_class(
        &mut self,
        mut parents: Vec<String>,
        args: Vec<Expr>,
        line: u32,
    ) -> Result<Expr, String> {
        while matches!(self.peek(), Tok::Ident(w) if w == "with") {
            self.advance();
            parents.push(self.ident()?);
            if self.is(&Tok::LBracket) {
                self.skip_bracket_group();
            }
        }
        self.anon_classes += 1;
        let name = format!("$anon{}", self.anon_classes);
        let params: Vec<String> = (0..args.len()).map(|i| format!("$a{i}")).collect();
        let ClassBody {
            body,
            methods,
            field_names,
        } = self.class_body(&name, false, &[], &params)?;
        let decl = ClassDecl {
            name: name.clone(),
            is_case: false,
            is_trait: false,
            parents,
            super_args: params.iter().cloned().map(Expr::Var).collect(),
            param_by_name: vec![false; params.len()],
            param_tys: vec![None; params.len()],
            param_defaults: vec![None; params.len()],
            first_list: None,
            params,
            body,
            field_names,
            methods,
            captures: Vec::new(),
        };
        self.declare_class(decl, line)?;
        Ok(Expr::New { name, args, line })
    }

    /// Parse a parenthesized, comma-separated argument list (cursor on `(`);
    /// consumes the closing `)`. An argument written `name = value` is a NAMED
    /// argument, kept as [`Expr::NamedArg`] for the call lowering to place. The
    /// `name` must be a bare identifier followed by a single `=` — `a == b` and
    /// `a += b` are ordinary expressions, and the lexer already gives those
    /// their own tokens.
    /// `e: _*` (Scala 3 also `e*`) — a varargs SPREAD, legal in an argument
    /// position only.
    /// It hands `e` itself to a repeated parameter instead of making it one
    /// element of one. Marked with the reserved [`SPREAD`] collection ctor so
    /// every generic expression walker still recurses into the operand, and
    /// stripped by `Compiler::adapt_args` at the call site that consumes it.
    fn spread_or(&mut self, e: Expr) -> Result<Expr, String> {
        let ascribed = self.is(&Tok::Colon)
            && matches!(self.peek_at(1), Tok::Ident(w) if w == "_")
            && matches!(self.peek_at(2), Tok::Star);
        // Scala 3 also spells it `xs*`, the `*` directly before the `)`.
        let starred = self.is(&Tok::Star) && matches!(self.peek_at(1), Tok::RParen);
        if ascribed {
            self.advance(); // `:`
            self.advance(); // `_`
        } else if !starred {
            return Ok(e);
        }
        self.advance(); // `*`
        Ok(Expr::Collection {
            targs: Vec::new(),
            ctor: SPREAD.to_string(),
            elems: vec![e],
        })
    }

    fn arg_list(&mut self) -> Result<Vec<Expr>, String> {
        self.eat(&Tok::LParen)?;
        // `f(1)(using 100)` — an explicitly supplied `using` clause. The
        // keyword only marks which clause this is; the arguments after it are
        // ordinary positional ones, and supplying them is what makes the
        // explicit form outrank the implicit scope.
        if matches!(self.peek(), Tok::Ident(w) if w == "using") {
            self.advance();
        }
        let mut args = Vec::new();
        if !self.is(&Tok::RParen) {
            loop {
                let named = match (self.peek(), self.toks.get(self.pos + 1).map(|t| &t.kind)) {
                    (Tok::Ident(w), Some(Tok::Assign)) if w != "_" => Some(w.clone()),
                    _ => None,
                };
                let a = match named {
                    Some(pname) => {
                        self.advance(); // name
                        self.advance(); // =
                        self.skip_seps();
                        Expr::NamedArg {
                            name: pname,
                            value: Box::new(wrap_arg_placeholders(self.expression()?)),
                        }
                    }
                    None => {
                        let line = self.line();
                        let e = wrap_arg_placeholders(self.expression()?);
                        // `xs: _*` is a SPREAD, not an ascription, so it is
                        // recognized first; any other `: T` here is the bare
                        // ascription form (`f(xs: Seq[Int])`). Inside an
                        // argument the only tokens that may follow an
                        // expression are `,` and `)`, so a `:` is unambiguous.
                        let e = self.spread_or(e)?;
                        self.ascription_tail(e, line)?
                    }
                };
                args.push(a);
                if self.is(&Tok::Comma) {
                    self.advance();
                    self.skip_seps();
                } else {
                    break;
                }
            }
        }
        self.eat(&Tok::RParen)?;
        Ok(args)
    }

    /// Parse `println(arg)` / `print(arg)` (the cursor is on the ident).
    fn print_call(&mut self, newline: bool) -> Result<Expr, String> {
        self.advance(); // println/print
        self.eat(&Tok::LParen)?;
        let arg = if self.is(&Tok::RParen) {
            None
        } else {
            let line = self.line();
            let e = self.expression()?;
            Some(Box::new(self.ascription_tail(e, line)?))
        };
        self.eat(&Tok::RParen)?;
        Ok(Expr::Println { newline, arg })
    }

    /// `if (cond) then [else els]` as a value-producing expression. Each branch
    /// is a single expression or a `{ … }` block (an [`Expr::Block`]); a missing
    /// `else` yields `Unit`.
    /// An `if`'s condition, cursor just past `if`: `( cond )`, or Scala 3's
    /// `cond then` with the parentheses optional and `then` ending it.
    fn if_condition(&mut self) -> Result<Expr, String> {
        if self.soft_keyword_ahead("then") {
            let cond = self.expression()?;
            self.eat_soft_keyword("then")?;
            return Ok(cond);
        }
        self.eat(&Tok::LParen)?;
        let cond = self.expression()?;
        self.eat(&Tok::RParen)?;
        Ok(cond)
    }

    fn if_expr(&mut self) -> Result<Expr, String> {
        self.eat(&Tok::If)?;
        let cond = self.if_condition()?;
        let then = self.branch_expr()?;
        // A line break may precede `else`; tolerate one defensively.
        let save = self.pos;
        self.skip_seps();
        let els = if self.is(&Tok::Else) {
            self.advance();
            Some(Box::new(self.branch_expr()?))
        } else {
            self.pos = save;
            None
        };
        Ok(Expr::If {
            cond: Box::new(cond),
            then: Box::new(then),
            els,
        })
    }

    /// `try body [catch { case … }] [finally body]` as a value-producing
    /// expression.
    ///
    /// The body and finalizer are parsed as *statement lists* (not
    /// [`branch_expr`](Self::branch_expr)) because a `try` block is usually
    /// several statements; a brace-less one-expression form (`try f() catch …`)
    /// is wrapped into a one-statement list so both shapes lower identically.
    ///
    /// A `try` with NEITHER a `catch` nor a `finally` is legal Scala — reference
    /// `scala` 3.8.4 compiles it and warns "A try without catch or finally is
    /// equivalent to putting its body in a block; no exceptions are handled" —
    /// so that is exactly what it lowers to here, a plain block. Handing it to
    /// the `Expr::Try` path instead would arm the whole unwind protocol for a
    /// construct that handles nothing.
    fn try_expr(&mut self) -> Result<Expr, String> {
        self.eat(&Tok::Try)?;
        let body = self.braced_or_single()?;
        // A line break may precede `catch`/`finally` (the lexer suppresses the
        // separator, but tolerate an explicit one as `if_expr` does for `else`).
        let save = self.pos;
        self.skip_seps();
        let catches = if self.is(&Tok::Catch) {
            self.advance();
            self.skip_seps();
            if self.is(&Tok::Case) {
                vec![self.inline_catch_arm()?]
            } else {
                self.catch_arms()?
            }
        } else {
            self.pos = save;
            Vec::new()
        };
        let save = self.pos;
        self.skip_seps();
        let finalizer = if self.is(&Tok::Finally) {
            self.advance();
            Some(self.braced_or_single()?)
        } else {
            self.pos = save;
            None
        };
        if catches.is_empty() && finalizer.is_none() {
            return Ok(Expr::Block(body));
        }
        Ok(Expr::Try {
            body,
            catches,
            finalizer,
        })
    }

    /// Scala 3's single-arm `catch case e: E => handler` on one line, with no
    /// brace around the arm. The handler is one statement (or a block), so the
    /// statements after the `try` are not swallowed into it.
    fn inline_catch_arm(&mut self) -> Result<MatchArm, String> {
        self.eat(&Tok::Case)?;
        let pat = self.pattern()?;
        let guard = if self.is(&Tok::If) {
            self.advance();
            Some(self.expression()?)
        } else {
            None
        };
        self.eat(&Tok::FatArrow)?;
        let body = self.braced_or_single()?;
        Ok(MatchArm { pat, guard, body })
    }

    /// The `{ case … }` arms of a `catch`. Scala also allows a brace-less
    /// single-expression handler function, which is not modeled; the `{ case … }`
    /// form is what real code writes.
    fn catch_arms(&mut self) -> Result<Vec<MatchArm>, String> {
        self.eat(&Tok::LBrace)?;
        self.skip_seps();
        let mut arms = Vec::new();
        while self.is(&Tok::Case) {
            arms.push(self.match_arm()?);
            self.skip_seps();
        }
        self.eat(&Tok::RBrace)?;
        if arms.is_empty() {
            return Err(format!(
                "scalars: `catch` requires at least one `case` (line {})",
                self.line()
            ));
        }
        Ok(arms)
    }

    /// An `if`/`match`-branch expression: a `{ … }` block (parsed to an
    /// [`Expr::Block`]) or a single expression.
    fn branch_expr(&mut self) -> Result<Expr, String> {
        self.skip_seps();
        if self.is(&Tok::LBrace) {
            self.advance();
            return Ok(Expr::Block(self.block()?));
        }
        // A brace-less branch that is an ASSIGNMENT (`if (p) c += x`) is a `Unit`
        // statement, not an expression — the same one-statement block a
        // brace-less lambda body takes.
        if self.assignment_ahead() {
            let line = self.line();
            let kind = self.simple_statement()?;
            return Ok(Expr::Block(vec![Stmt { line, kind }]));
        }
        self.expression()
    }

    /// `scrutinee match { case … }` — the cursor is on `match`, `scrut` already
    /// parsed.
    fn match_expr(&mut self, scrut: Expr) -> Result<Expr, String> {
        self.eat(&Tok::Match)?;
        self.skip_seps();
        self.eat(&Tok::LBrace)?;
        self.skip_seps();
        let mut arms = Vec::new();
        while self.is(&Tok::Case) {
            arms.push(self.match_arm()?);
            self.skip_seps();
        }
        self.eat(&Tok::RBrace)?;
        if arms.is_empty() {
            return Err(format!(
                "scalars: `match` requires at least one `case` (line {})",
                self.line()
            ));
        }
        Ok(Expr::Match {
            scrut: Box::new(scrut),
            arms,
        })
    }

    /// Whether the cursor is on a `{` that opens a pattern-matching anonymous
    /// function — a brace whose first token (past statement separators) is `case`.
    fn at_case_block(&self) -> bool {
        if !self.is(&Tok::LBrace) {
            return false;
        }
        let mut i = self.pos + 1;
        while matches!(
            self.toks.get(i).map(|t| &t.kind),
            Some(Tok::Newline | Tok::Semi)
        ) {
            i += 1;
        }
        matches!(self.toks.get(i).map(|t| &t.kind), Some(Tok::Case))
    }

    /// `{ case p1 => e1; case p2 => e2 }` — Scala's pattern-matching anonymous
    /// function, which is a one-parameter lambda matching on its argument.
    fn case_lambda(&mut self) -> Result<Expr, String> {
        self.eat(&Tok::LBrace)?;
        self.skip_seps();
        let mut arms = Vec::new();
        while self.is(&Tok::Case) {
            arms.push(self.match_arm()?);
            self.skip_seps();
        }
        self.eat(&Tok::RBrace)?;
        let param = "$case".to_string();
        Ok(Expr::Lambda {
            params: vec![param.clone()],
            body: Box::new(Expr::Match {
                scrut: Box::new(Expr::Var(param)),
                arms,
            }),
            // Scala reads a `{ case … }` literal as a `PartialFunction` when one
            // is expected and as a total `FunctionN` otherwise. There are no
            // static types here, so it is always built as a partial function —
            // which behaves as the total one everywhere else, because applying it
            // where no arm matches still raises `MatchError`.
            partial: true,
        })
    }

    /// One `case pat [if guard] => body` arm. The body runs to the next `case`,
    /// the closing `}`, or EOF.
    fn match_arm(&mut self) -> Result<MatchArm, String> {
        self.eat(&Tok::Case)?;
        let pat = self.pattern()?;
        let guard = if self.is(&Tok::If) {
            self.advance();
            Some(self.expression()?)
        } else {
            None
        };
        self.eat(&Tok::FatArrow)?;
        self.skip_seps();
        let mut body = Vec::new();
        while !self.is(&Tok::Case) && !self.is(&Tok::RBrace) && !self.is(&Tok::Eof) {
            body.push(self.statement()?);
            self.skip_seps();
        }
        Ok(MatchArm { pat, guard, body })
    }

    /// A `case` pattern, at Scala's outermost `Pattern` precedence: one or more
    /// [`Self::pattern_cons`] branches separated by `|`.
    fn pattern(&mut self) -> Result<Pattern, String> {
        let first = self.pattern_cons()?;
        if !self.is_bar() {
            return Ok(first);
        }
        let mut alts = vec![first];
        while self.is_bar() {
            self.advance();
            self.skip_seps();
            alts.push(self.pattern_cons()?);
        }
        Ok(Pattern::Alt(alts))
    }

    /// Whether the next token is the alternation `|` (lexed as a symbolic op).
    fn is_bar(&self) -> bool {
        matches!(self.peek(), Tok::Op(o) if o == "|")
    }

    /// Scala's `Pattern3` — the infix patterns. `::` is right-associative, so
    /// `a :: b :: rest` nests as `a :: (b :: rest)`; `:+` (the
    /// `scala.collection.:+` extractor) shares its precedence but is
    /// left-associative, so `xs :+ a :+ b` nests as `(xs :+ a) :+ b`; and `+:`
    /// binds tighter than both (precedence goes by the first character) and is
    /// right-associative. The two collection extractors become constructor
    /// patterns named by their operator.
    fn pattern_cons(&mut self) -> Result<Pattern, String> {
        let mut head = self.pattern_prepend()?;
        while matches!(self.peek(), Tok::Op(o) if o == ":+") {
            self.advance();
            self.skip_seps();
            let last = self.pattern_prepend()?;
            head = Pattern::Constructor {
                name: ":+".to_string(),
                elems: vec![head, last],
            };
        }
        if self.is(&Tok::ColonColon) {
            self.advance();
            self.skip_seps();
            let tail = self.pattern_cons()?;
            return Ok(Pattern::Cons(Box::new(head), Box::new(tail)));
        }
        // `h #:: t` — `LazyList.#::`'s extractor, right-associative like `::`.
        if self.is(&Tok::HashColonColon) {
            self.advance();
            self.skip_seps();
            let tail = self.pattern_cons()?;
            return Ok(Pattern::Constructor {
                name: "#::".to_string(),
                elems: vec![head, tail],
            });
        }
        Ok(head)
    }

    /// The right-associative `h +: t` and `h *: t` patterns — see [`Self::pattern_cons`].
    fn pattern_prepend(&mut self) -> Result<Pattern, String> {
        let head = self.pattern_primary()?;
        let op = match self.peek() {
            Tok::Op(o) if o == "+:" || o == "*:" => Some(o.clone()),
            _ => None,
        };
        if let Some(name) = op {
            self.advance();
            self.skip_seps();
            let tail = self.pattern_prepend()?;
            return Ok(Pattern::Constructor {
                name,
                elems: vec![head, tail],
            });
        }
        Ok(head)
    }

    /// A simple `case` pattern: literal, `_` wildcard, `_*` sequence wildcard,
    /// variable binding, `name @ pat` binder, typed `name: Type` / `_: Type`,
    /// constructor/extractor `Foo(x, …)`, or a tuple `(a, b)`.
    fn pattern_primary(&mut self) -> Result<Pattern, String> {
        // `case scala.util.Success(x)`: the library's own names need no path.
        while matches!(self.peek(), Tok::Ident(w) if w == "scala" || w == "util")
            && self.peek_at(1) == &Tok::Dot
        {
            self.advance();
            self.advance();
        }
        match self.peek().clone() {
            Tok::Int(n) => {
                self.advance();
                Ok(Pattern::Literal(Expr::Int(n)))
            }
            // A literal in PATTERN position is only ever compared for equality,
            // never used in arithmetic, so its width cannot be observed — a
            // `Long` pattern keeps the `Int` node and needs no separate lowering.
            Tok::Long(n) => {
                self.advance();
                Ok(Pattern::Literal(Expr::Int(n)))
            }
            // A `Float` literal in PATTERN position is only ever compared
            // for equality against a value the analysis already narrowed, so
            // it keeps the `Double` node — the same reason a `Long` pattern
            // does.
            Tok::Float(f) | Tok::Float32(f) => {
                self.advance();
                Ok(Pattern::Literal(Expr::Float(f)))
            }
            Tok::Str(s) => {
                self.advance();
                Ok(Pattern::Literal(Expr::Str(s)))
            }
            Tok::Char(c) => {
                self.advance();
                Ok(Pattern::Literal(Expr::Char(c)))
            }
            Tok::True => {
                self.advance();
                Ok(Pattern::Literal(Expr::Bool(true)))
            }
            Tok::False => {
                self.advance();
                Ok(Pattern::Literal(Expr::Bool(false)))
            }
            Tok::Null => {
                self.advance();
                Ok(Pattern::Literal(Expr::Null))
            }
            // A negative numeric literal pattern (`case -1 =>`).
            Tok::Minus => {
                self.advance();
                match self.advance() {
                    Tok::Int(n) | Tok::Long(n) => Ok(Pattern::Literal(Expr::Int(n.wrapping_neg()))),
                    Tok::Float(f) | Tok::Float32(f) => Ok(Pattern::Literal(Expr::Float(-f))),
                    other => Err(format!(
                        "scalars: expected a numeric literal after `-` in a pattern, found {other} (line {})",
                        self.line()
                    )),
                }
            }
            Tok::Ident(name) => {
                let quoted = self.toks[self.pos].quoted;
                self.advance();
                // `case Color.Red =>` / `case Shape.Circle(r) =>` — an enum case
                // qualified by its enum is the bare case (see `enum_decl`).
                let name = match self.enums.get(&name).cloned() {
                    Some(cases) if self.is(&Tok::Dot) => {
                        self.advance();
                        let case = self.ident()?;
                        if !cases.contains(&case) {
                            return Err(format!(
                                "scalars: value {case} is not a member of {name} (line {})",
                                self.line()
                            ));
                        }
                        case
                    }
                    _ => name,
                };
                // `case Outer.Inner(x)` / `case Outer.Obj =>` — a member of an
                // object, which the flat namespace holds under its own name.
                let mut name = name;
                let mut qualifier: Option<String> = None;
                while self.is(&Tok::Dot)
                    && name.chars().next().is_some_and(char::is_uppercase)
                    && matches!(self.peek_at(1), Tok::Ident(n) if n.chars().next().is_some_and(char::is_uppercase))
                {
                    self.advance();
                    qualifier = Some(name);
                    name = self.ident()?;
                }
                // `Foo(sub, …)` — a constructor/extractor pattern.
                if self.is(&Tok::LParen) {
                    self.advance();
                    self.skip_seps();
                    let mut elems = Vec::new();
                    if !self.is(&Tok::RParen) {
                        loop {
                            elems.push(self.pattern()?);
                            if self.is(&Tok::Comma) {
                                self.advance();
                                self.skip_seps();
                            } else {
                                break;
                            }
                        }
                    }
                    self.eat(&Tok::RParen)?;
                    // `Tuple2(a, b)` is `scala.Tuple2.unapply` — the same match
                    // as the tuple pattern `(a, b)`.
                    let tuple_arity = name
                        .strip_prefix("Tuple")
                        .and_then(|n| n.parse::<usize>().ok());
                    if tuple_arity.is_some_and(|n| n >= 1 && n == elems.len()) {
                        return Ok(Pattern::Tuple(elems));
                    }
                    return Ok(Pattern::Constructor { name, elems });
                }
                if self.is(&Tok::Colon) {
                    self.advance();
                    let ty = self.type_ref_no_arrow()?;
                    Ok(Pattern::Typed { name, ty })
                } else if self.is(&Tok::At) {
                    // `name @ pat` — bind the whole scrutinee, then match `pat`.
                    // `name @ _*` is the *named* sequence wildcard, which binds
                    // the trailing elements rather than the scrutinee.
                    self.advance();
                    self.skip_seps();
                    let inner = self.pattern_cons()?;
                    if inner == Pattern::Rest(None) {
                        return Ok(Pattern::Rest(Some(name)));
                    }
                    Ok(Pattern::At {
                        name,
                        pat: Box::new(inner),
                    })
                } else if name == "_" {
                    // `_*` — the trailing sequence wildcard.
                    if self.is(&Tok::Star) {
                        self.advance();
                        return Ok(Pattern::Rest(None));
                    }
                    Ok(Pattern::Wildcard)
                } else if let Some(owner) = qualifier {
                    // `Color.Red` — a member of an object, compared by `==`.
                    Ok(Pattern::Literal(Expr::Method {
                        recv: Box::new(Expr::Var(owner)),
                        name,
                        args: Vec::new(),
                        line: self.line(),
                    }))
                } else if quoted {
                    // `` `n` `` — compare against the value of `n`.
                    Ok(Pattern::Stable(name))
                } else if name.chars().next().is_some_and(|c| c.is_uppercase()) {
                    // A capitalized bare identifier is a stable-identifier
                    // pattern (`case None =>`), matched by `==`, not a binding.
                    Ok(Pattern::Stable(name))
                } else if self.is(&Tok::Star) {
                    // `rest*` — Scala 3's spelling of the named sequence
                    // wildcard `rest @ _*`.
                    self.advance();
                    Ok(Pattern::Rest(Some(name)))
                } else {
                    Ok(Pattern::Bind(name))
                }
            }
            // `case (a, b) =>` — a tuple pattern. A single parenthesized pattern
            // is just grouping, as in Scala.
            Tok::LParen => {
                self.advance();
                self.skip_seps();
                let mut elems = vec![self.pattern()?];
                while self.is(&Tok::Comma) {
                    self.advance();
                    self.skip_seps();
                    elems.push(self.pattern()?);
                }
                self.eat(&Tok::RParen)?;
                if elems.len() == 1 {
                    Ok(elems.pop().unwrap())
                } else {
                    Ok(Pattern::Tuple(elems))
                }
            }
            // `case s"key=$v" =>` — the `s` interpolator's extractor,
            // `StringContext.s.unapplySeq`, a glob over the literal parts. Each
            // spliced name binds the text its wildcard matched. Carried as a
            // value-position extractor whose name holds the parts (see
            // [`SGLOB_PATTERN`]); `$_` binds nothing. A CUSTOM interpolator
            // `case id"…"` is `StringContext(parts…).id`'s extractor, carried
            // the same way under [`SCPAT_PATTERN`].
            Tok::InterpStr {
                raw,
                is_f: false,
                parts,
                exprs,
                custom,
                ..
            } if !raw || custom.is_some() => {
                let line = self.line();
                self.advance();
                let mut elems = Vec::with_capacity(exprs.len());
                for e in &exprs {
                    let e = e.trim();
                    let is_ident = e
                        .chars()
                        .next()
                        .is_some_and(|c| c.is_alphabetic() || c == '_')
                        && e.chars().all(|c| c.is_alphanumeric() || c == '_');
                    elems.push(match e {
                        "_" => Pattern::Wildcard,
                        _ if is_ident => Pattern::Bind(e.to_string()),
                        _ => {
                            return Err(format!(
                                "scalars: unsupported pattern `${{{e}}}` in an interpolated pattern on line {line}"
                            ))
                        }
                    });
                }
                let mut name = match &custom {
                    Some(id) => format!("{SCPAT_PATTERN}{id}\u{1}"),
                    None => SGLOB_PATTERN.to_string(),
                };
                name.push_str(&parts.join("\u{1}"));
                Ok(Pattern::Constructor { name, elems })
            }
            other => Err(format!(
                "scalars: unsupported pattern {other} on line {}",
                self.line()
            )),
        }
    }

    /// Build the desugared concatenation for an interpolated string. `s`/`raw`
    /// splices concatenate directly; `f` splices wrap each value in an
    /// [`Expr::Format`] with its spec (defaulting to `%s`). A leading empty
    /// `parts[0]` (`s"$x"`) still makes the whole chain a `String.+`, so a
    /// numeric first splice concatenates rather than adds.
    fn build_interp(
        &mut self,
        _raw: bool,
        is_f: bool,
        parts: &[String],
        exprs: &[String],
        fmts: &[Option<String>],
    ) -> Result<Expr, String> {
        let mut result = Expr::Str(parts[0].clone());
        for (idx, esrc) in exprs.iter().enumerate() {
            let mut val = parse_fragment(esrc, &self.enums)?;
            if is_f {
                let spec = fmts[idx].clone().unwrap_or_else(|| "%s".to_string());
                val = Expr::Format {
                    value: Box::new(val),
                    spec,
                    line: 0,
                };
            }
            result = Expr::Binary {
                op: BinOp::Add,
                lhs: Box::new(result),
                rhs: Box::new(val),
            };
            result = Expr::Binary {
                op: BinOp::Add,
                lhs: Box::new(result),
                rhs: Box::new(Expr::Str(parts[idx + 1].clone())),
            };
        }
        Ok(result)
    }

    fn ident(&mut self) -> Result<String, String> {
        match self.advance() {
            Tok::Ident(s) => Ok(s),
            other => Err(format!(
                "scalars: expected an identifier but found {other} on line {}",
                self.line()
            )),
        }
    }
}

/// The receiver type an extension is registered under. A receiver that is
/// itself one of the extension's type parameters (`extension [A](a: A)`)
/// accepts a receiver of ANY type, so it is registered as `Any`; one that
/// merely MENTIONS a parameter (`List[A]`, `(A, A)`) keeps its shape, which
/// is all a runtime type test can check after erasure anyway.
fn extension_receiver_key(recv_ty: &str, tparams: &[String]) -> String {
    // `fa: F[A]` over a type constructor `F` is likewise any type at all.
    let head = recv_ty.split('[').next().unwrap_or(recv_ty).trim();
    if tparams.iter().any(|t| t == head) {
        "Any".to_string()
    } else {
        recv_ty.to_string()
    }
}

/// The symbolic name a `def` may declare at `t`: any operator, those with a
/// token of their own included.
fn def_operator(t: &Tok) -> Option<String> {
    let own = match t {
        Tok::Op(op) | Tok::OpAssign(op) => op,
        Tok::AndAnd => "&&",
        Tok::OrOr => "||",
        Tok::ColonColon => "::",
        Tok::HashColonColon => "#::",
        Tok::RArrow => "->",
        Tok::Tilde => "~",
        Tok::Not => "!",
        Tok::At => "@",
        Tok::PlusAssign => "+=",
        Tok::MinusAssign => "-=",
        Tok::StarAssign => "*=",
        Tok::SlashAssign => "/=",
        Tok::PercentAssign => "%=",
        _ => return dotted_operator(t).map(str::to_string),
    };
    Some(own.to_string())
}

/// Whether a symbolic name is an assignment operator (SLS 6.12.4): it ends in
/// `=`, does not start with one, and is not a comparison.
fn is_assignment_name(op: &str) -> bool {
    op.ends_with('=') && !op.starts_with('=') && !matches!(op, "<=" | ">=" | "!=")
}

/// The method name of an operator token written in the dotted form (`n.+(1)`,
/// `"a".*(3)`, `a.<(b)`). Scala has no separate operator namespace — every
/// operator is a method — so the two spellings are the same call, dispatched by
/// [`crate::host`]'s `operator_method`. `None` for a token that cannot name a
/// method, which keeps the ordinary "expected an identifier" diagnostic.
fn dotted_operator(t: &Tok) -> Option<&'static str> {
    Some(match t {
        Tok::Plus => "+",
        Tok::Minus => "-",
        Tok::Star => "*",
        Tok::Slash => "/",
        Tok::Percent => "%",
        Tok::Lt => "<",
        Tok::Gt => ">",
        Tok::Le => "<=",
        Tok::Ge => ">=",
        Tok::EqEq => "==",
        Tok::NotEq => "!=",
        Tok::Tilde => "~",
        Tok::Not => "!",
        _ => return None,
    })
}

/// Parse a single expression from a splice source fragment (an interpolation's
/// `$id` / `${expr}`). Runs a fresh sub-parser so the fragment can be any
/// expression the grammar accepts.
fn parse_fragment(src: &str, enums: &HashMap<String, Vec<String>>) -> Result<Expr, String> {
    let mut p = Parser::new(crate::lexer::lex(src)?);
    // A splice sees the enclosing unit's enums: `s"${Color.Red}"`.
    p.enums = enums.clone();
    p.skip_seps();
    // Scala's `${…}` holds a BLOCK, not just an expression, so a splice may
    // declare and sequence (`s"${ val q = 3; q * 2 }"`, which used to be
    // `unexpected token Val in expression`). Statements are read to the end of
    // the fragment.
    //
    // A lone expression statement is handed back UNWRAPPED so the ordinary
    // `$id` / `${a + b}` splice reaches `build_interp` as the expression it
    // always did — that function infers the first splice's numeric type to
    // decide whether `+` concatenates or adds, and a `Block` around it would
    // hide that.
    let mut stmts = Vec::new();
    while !p.is(&Tok::Eof) {
        stmts.push(p.statement()?);
        p.skip_seps();
    }
    if let [Stmt {
        kind: StmtKind::Expr(_),
        ..
    }] = stmts.as_slice()
    {
        if let Some(Stmt {
            kind: StmtKind::Expr(e),
            ..
        }) = stmts.pop()
        {
            return Ok(e);
        }
    }
    Ok(Expr::Block(stmts))
}

/// If `e` contains underscore placeholders, rewrite it into a [`Expr::Lambda`]
/// whose synthetic parameters (`$ph0`, `$ph1`, …) replace the placeholders
/// left-to-right — Scala's `_ + 1` ⇒ `x => x + 1`, `_ + _` ⇒ `(a, b) => a + b`.
/// A placeholder inside an already-wrapped nested lambda is left untouched (the
/// walk does not descend into a `Lambda`).
/// [`wrap_placeholders`] for one ARGUMENT of a call. Scala expands a placeholder
/// at the smallest expression that *properly contains* it, so an argument that is
/// nothing but `_` is not itself that expression — the enclosing call is. Wrapping
/// it here instead would make `xs.map(f(_))` pass `f` the identity function rather
/// than eta-expanding to `x => f(x)`; when `f` accepts any value that is a wrong
/// answer, not an error (`xs.map(m(_))` looked up the *function* as a map key).
fn wrap_arg_placeholders(e: Expr) -> Expr {
    if matches!(e, Expr::Placeholder) {
        return e;
    }
    wrap_placeholders(e)
}

/// The collection `recv.name` constructs when it is a factory of the mutable
/// package: `mutable.Map` for both `mutable.Map[K, V](…)` and
/// `mutable.Map.empty[K, V]`.
fn mutable_instance(recv: &Expr, name: &str) -> Option<String> {
    let kind = match recv {
        Expr::Method {
            recv: pkg,
            name: kind,
            args,
            ..
        } if name == "empty" && args.is_empty() && is_mutable_pkg(pkg) => kind,
        _ if is_mutable_pkg(recv) => name,
        _ => return None,
    };
    mutable_factory_name(kind).then(|| format!("mutable.{kind}"))
}

/// `Array.ofDim[T](d1, d2, …)`: the innermost dimension is `new Array[T](dN)`,
/// and each outer one an `Array` of that many fresh inner arrays — built as
/// `(0 until d).map(_ => inner).toArray`, so no two rows share storage.
fn of_dim(dims: &[Expr], ty: String, line: u32) -> Expr {
    let (outer, rest) = dims.split_first().expect("ofDim has a dimension");
    if rest.is_empty() {
        return Expr::Call {
            name: NEW_ARRAY.to_string(),
            args: vec![outer.clone(), Expr::Str(ty)],
            line,
        };
    }
    let method = |recv: Expr, name: &str, args: Vec<Expr>| Expr::Method {
        recv: Box::new(recv),
        name: name.to_string(),
        args,
        line,
    };
    let row = Expr::Lambda {
        params: vec!["_$dim".to_string()],
        body: Box::new(of_dim(rest, ty, line)),
        partial: false,
    };
    let rows = method(
        method(Expr::Int(0), "until", vec![outer.clone()]),
        "map",
        vec![row],
    );
    method(rows, "toArray", Vec::new())
}

/// The application `e` of the library factory `name` to the type arguments
/// `targs`, its arguments typed by them. A collection keeps them as well.
fn library_application(mut e: Expr, name: &str, targs: Vec<String>) -> Expr {
    if targs.is_empty() {
        return e;
    }
    e = expect(e, &format!("{name}[{}]", targs.join(",")));
    if let Expr::Collection { targs: t, .. } = &mut e {
        *t = targs;
    }
    e
}

/// Expand the placeholders of a call whose argument list holds a BARE `_`.
///
/// Scala expands at the smallest expression that PROPERLY contains the
/// placeholder. An argument that is nothing but `_` is not that expression — the
/// call around it is: `xs.map(f(_))` is `xs.map(x => f(x))`, `math.abs(_)` is
/// `x => math.abs(x)`, and `println(xs.map(_))` prints the function
/// `x => xs.map(x)` (verified against Scala 3.8.4, which answers a
/// `T$$$Lambda@…` there rather than a list). [`wrap_arg_placeholders`] therefore
/// declines to wrap a bare argument, and THIS is the boundary that picks it up —
/// applied wherever an argument list becomes a node.
///
/// Without it the bare placeholder escapes outward to the enclosing statement,
/// where [`expand_statement_placeholders`] would lift the WHOLE statement into a
/// function: `println(xs.map(_))` would build `$ph0 => println(xs.map($ph0))`,
/// evaluate it, discard it, and print nothing at all.
///
/// The call is only PROVISIONALLY the boundary. When it turns out to be an
/// operand of a larger expression — `_.compareTo(_) < 0`, `f(_) + 1` — that
/// expression is the one Scala expands at, so the lambda built here names its
/// parameters with [`ETA_PARAM`] for the enclosing boundary to recognize and
/// absorb (see [`absorb_eta`]).
fn eta_bare_args(e: Expr) -> Expr {
    let bare = match &e {
        Expr::Method { args, .. }
        | Expr::Call { args, .. }
        | Expr::New { args, .. }
        | Expr::Collection { elems: args, .. } => {
            args.iter().any(|a| matches!(a, Expr::Placeholder))
        }
        _ => false,
    };
    if bare {
        wrap_placeholders_as(e, ETA_PARAM)
    } else {
        e
    }
}

/// Expand `_` placeholders at a STATEMENT boundary.
///
/// Scala expands a placeholder at the smallest enclosing *expression*, and a
/// block statement is one of those boundaries — which is what makes the brace
/// form of an argument (`xs.map { _ * 2 }`) mean the same function the
/// parenthesized form (`xs.map(_ * 2)`) does, and what lets a placeholder stand
/// as a `val`'s initializer (`val f: Int => Int = _ + 1`). A brace argument
/// parses as [`Expr::Block`], whose statements all flow through
/// [`Parser::statement`], so expanding here covers every nesting of it
/// (`{ println("s"); _ + 1 }` expands the trailing statement and leaves the
/// leading one alone, exactly as Scala does).
///
/// Only a statement that is nothing BUT a placeholder is left alone, matching
/// [`wrap_arg_placeholders`]: Scala 3 rejects `xs.map { _ }` with "Unbound
/// placeholder parameter", so wrapping it into the identity function here would
/// answer where the reference refuses.
///
/// This can only ever change a tree that CONTAINS a placeholder, and every such
/// tree was a hard compile error before ("`_` placeholder outside an argument"),
/// so no program that ran can observe the difference.
fn expand_statement_placeholders(kind: &mut StmtKind) {
    let slot = match kind {
        StmtKind::Expr(e) => e,
        StmtKind::Local { init: Some(e), .. } => e,
        StmtKind::Return(Some(e)) => e,
        StmtKind::Assign { value, .. } => value,
        StmtKind::PlaceAssign { value, .. } => value,
        StmtKind::Destructure { init, .. } => init,
        _ => return,
    };
    let taken = std::mem::replace(slot, Expr::Tuple(Vec::new()));
    *slot = wrap_arg_placeholders(taken);
}

fn wrap_placeholders(e: Expr) -> Expr {
    wrap_placeholders_as(e, "$ph")
}

/// The parameter prefix of a provisional lambda [`eta_bare_args`] built.
const ETA_PARAM: &str = "$eta";

fn wrap_placeholders_as(e: Expr, prefix: &str) -> Expr {
    let mut n = 0usize;
    let mut body = e;
    replace_placeholders(&mut body, &mut n, prefix);
    if n == 0 {
        return body;
    }
    let params = (0..n).map(|i| format!("{prefix}{i}")).collect();
    Expr::Lambda {
        params,
        body: Box::new(body),
        partial: false,
    }
}

/// An OPERAND that is a provisional [`eta_bare_args`] lambda belongs to the
/// expression being expanded: `_.compareTo(_) < 0` is `(a, b) =>
/// a.compareTo(b) < 0`, not a function compared with zero. The lambda is
/// applied to this expansion's next parameters, which is that expression with
/// its parameters substituted. Answers whether it absorbed one; the node it
/// built is complete and must not be walked again. A provisional lambda in ARGUMENT position is
/// left alone — an argument is a real boundary, and the lambda is already its
/// expansion.
fn absorb_eta(e: &mut Expr, n: &mut usize, prefix: &str) -> bool {
    let Expr::Lambda { params, .. } = &*e else {
        return false;
    };
    if !params.first().is_some_and(|p| p.starts_with(ETA_PARAM)) {
        return false;
    }
    let args = (0..params.len())
        .map(|i| Expr::Var(format!("{prefix}{}", *n + i)))
        .collect();
    *n += params.len();
    let lambda = std::mem::replace(e, Expr::Tuple(Vec::new()));
    *e = Expr::Method {
        recv: Box::new(lambda),
        name: "apply".to_string(),
        args,
        line: 0,
    };
    true
}

/// Replace each [`Expr::Placeholder`] with `Var({prefix}{n})`, bumping `n`. Does not
/// recurse into a nested `Lambda` (its placeholders already belong to it).
fn replace_placeholders(e: &mut Expr, n: &mut usize, prefix: &str) {
    match e {
        Expr::Placeholder => {
            *e = Expr::Var(format!("{prefix}{n}"));
            *n += 1;
        }
        Expr::Lambda { .. } => {}
        Expr::Unary { rhs, .. } => {
            if !absorb_eta(rhs, n, prefix) {
                replace_placeholders(rhs, n, prefix);
            }
        }
        Expr::Binary { lhs, rhs, .. } => {
            if !absorb_eta(lhs, n, prefix) {
                replace_placeholders(lhs, n, prefix);
            }
            if !absorb_eta(rhs, n, prefix) {
                replace_placeholders(rhs, n, prefix);
            }
        }
        Expr::Method { recv, args, .. } => {
            if !absorb_eta(recv, n, prefix) {
                replace_placeholders(recv, n, prefix);
            }
            for a in args {
                replace_placeholders(a, n, prefix);
            }
        }
        Expr::Call { args, .. } => {
            for a in args {
                replace_placeholders(a, n, prefix);
            }
        }
        Expr::New { args, .. } | Expr::Tuple(args) | Expr::Collection { elems: args, .. } => {
            for a in args {
                replace_placeholders(a, n, prefix);
            }
        }
        Expr::Println { arg: Some(a), .. } => replace_placeholders(a, n, prefix),
        // `xs.foreach(t += _)` is `x => t += x`: the right operand of a
        // compound assignment is an operand like any other.
        Expr::CompoundAssign { target, value, .. } => {
            replace_placeholders(target, n, prefix);
            replace_placeholders(value, n, prefix);
        }
        Expr::Format { value, .. } => replace_placeholders(value, n, prefix),
        // `_.copy(sal = 0)` — the receiver of a `copy` is an operand like any
        // method receiver.
        Expr::Copy { recv, updates, .. } => {
            replace_placeholders(recv, n, prefix);
            for (_, v) in updates {
                replace_placeholders(v, n, prefix);
            }
        }
        Expr::If { cond, then, els } => {
            replace_placeholders(cond, n, prefix);
            replace_placeholders(then, n, prefix);
            if let Some(e) = els {
                replace_placeholders(e, n, prefix);
            }
        }
        // `_ match { case … }` is `x => x match { case … }`: the scrutinee is an
        // operand of the match expression. The arms are separate expressions,
        // so a placeholder inside one belongs to that arm, not to this lambda.
        Expr::Match { scrut, .. } => replace_placeholders(scrut, n, prefix),
        // Placeholders do not reach across a block/comprehension boundary
        // (Scala's placeholder scope is the enclosing expression), and the other
        // arms carry no sub-expressions.
        _ => {}
    }
}

/// Destructure an infix range expression (`a to b`, `a until b by s`) into the
/// generator form a `for` lowers to a counted loop. Anything else is `None` — a
/// collection generator, or a `Range` value that stays a value.
fn as_range(e: &Expr) -> Option<(Expr, Expr, bool, Option<Expr>)> {
    match e {
        Expr::Method {
            recv, name, args, ..
        } if name == "by" && args.len() == 1 => {
            let (start, end, inclusive, _) = as_range(recv)?;
            Some((start, end, inclusive, Some(args[0].clone())))
        }
        Expr::Method {
            recv, name, args, ..
        } if (name == "to" || name == "until") && args.len() == 1 => {
            Some(((**recv).clone(), args[0].clone(), name == "to", None))
        }
        _ => None,
    }
}

/// Map a token to a compound-assignment operator, if it is one.
/// Render one token of a type-argument clause back into the type string.
///
/// Only the spellings that can carry a width are reproduced — names, nesting,
/// separators. Anything else (a variance annotation, a bound, a wildcard) is
/// dropped, which leaves a string that names no width and so narrows nothing.
fn type_tok_text(t: &Tok) -> String {
    match t {
        Tok::Ident(w) => w.clone(),
        Tok::LBracket => "[".to_string(),
        Tok::RBracket => "]".to_string(),
        // A tuple/parameter group keeps its parentheses, so a `(Int, String)`
        // type stays readable as one and its ARITY survives.
        Tok::LParen => "(".to_string(),
        Tok::RParen => ")".to_string(),
        Tok::Comma => ",".to_string(),
        Tok::Dot => ".".to_string(),
        // A UNION or INTERSECTION inside the group. Dropping these left
        // `(Int | Long)` spelled `(IntLong)` — a name no type has, so the
        // pattern matched nothing. Parentheses are the only way to write one in
        // a pattern (a bare `|` there is alternation), so this is where every
        // union pattern arrives.
        Tok::Op(o) if o == "|" || o == "&" || o == CONTEXT_ARROW => o.clone(),
        Tok::FatArrow => "=>".to_string(),
        _ => String::new(),
    }
}

/// Whether an expression is a bare SELECTION — `recv.name` with no argument
/// list — and so can stand left of an `=`.
///
/// A selection reaches the parser as a zero-argument [`Expr::Method`], the same
/// node a zero-arg call makes; `x.foo() = 1` is not assignable in Scala either,
/// and the two are indistinguishable here, so both are accepted and the
/// compiler's member lookup is what rejects a non-field.
fn selection_target(e: &Expr) -> bool {
    matches!(e, Expr::Method { args, .. } if args.is_empty())
}

/// The operator `op=` stands for when it EXPANDS to `x = x op e` rather than
/// calling a member: every [`Tok::OpAssign`] except `++=`/`--=`, which are
/// a growable collection's own methods and lower as calls.
fn expanding_op_assign(op_assign: &str) -> Option<&str> {
    match op_assign {
        "++=" | "--=" => None,
        _ => op_assign.strip_suffix('='),
    }
}

/// `target op= value` for an operator no standard receiver defines an `op=`
/// member for, which SLS 6.12.4 reads as `target = target.op(value)` — the
/// operator applied as a METHOD of the target even when it ends in `:`, so
/// `xs ::= 0` is `xs = xs.::(0)`, i.e. `0 :: xs`, and `xs +:= 0` is `0 +: xs`.
fn op_assign_stmt(target: Expr, sym: &str, value: Expr, line: u32) -> Result<StmtKind, String> {
    let updated = if sym == "::" {
        Expr::Binary {
            op: BinOp::Cons,
            lhs: Box::new(value),
            rhs: Box::new(target.clone()),
        }
    } else {
        Expr::Method {
            recv: Box::new(target.clone()),
            name: sym.to_string(),
            args: vec![value],
            line,
        }
    };
    match target {
        Expr::Var(name) => Ok(StmtKind::Assign {
            name,
            op: AssignOp::Assign,
            value: updated,
        }),
        place if selection_target(&place) => Ok(StmtKind::PlaceAssign {
            place,
            op: AssignOp::Assign,
            value: updated,
        }),
        _ => Err(format!(
            "scalars: `{sym}=` needs a variable or field on the left (line {line})"
        )),
    }
}

fn assign_op(t: &Tok) -> Option<AssignOp> {
    Some(match t {
        Tok::Assign => AssignOp::Assign,
        Tok::PlusAssign => AssignOp::Add,
        Tok::MinusAssign => AssignOp::Sub,
        Tok::StarAssign => AssignOp::Mul,
        Tok::SlashAssign => AssignOp::Div,
        Tok::PercentAssign => AssignOp::Mod,
        _ => return None,
    })
}

/// Binary operator + its binding power (higher binds tighter).
/// The `(binding power, right-associative)` of a symbolic method operator, per
/// the SLS: precedence comes from the operator's first character — `:` sits with
/// `::` just below `+`/`-` — and an operator whose name ends in `:` is
/// right-associative.
fn symbolic_op(sym: &str) -> (u8, bool) {
    (first_char_prec(sym.chars().next()), sym.ends_with(':'))
}

/// The SLS operator-precedence table, keyed by an operator's first character
/// (lowest binding first):
///
/// ```text
///   |  ^  &  = !  < >  :  + -  * / %  (anything else)
/// ```
///
/// `&&` and `||` are not special-cased in Scala either — they take their
/// precedence from `&` and `|` like any other symbolic name, which is what makes
/// `a | b && c` read as `a | (b && c)`.
fn first_char_prec(c: Option<char>) -> u8 {
    match c {
        Some('|') => 1,
        Some('^') => 2,
        Some('&') => 3,
        Some('=' | '!') => 4,
        Some('<' | '>') => 5,
        Some(':') => 6,
        Some('+' | '-') => 7,
        Some('*' | '/' | '%') => 8,
        _ => 9,
    }
}

fn binop(t: &Tok) -> Option<(BinOp, u8)> {
    Some(match t {
        Tok::OrOr => (BinOp::Or, 1),
        Tok::AndAnd => (BinOp::And, 3),
        Tok::EqEq => (BinOp::Eq, 4),
        Tok::NotEq => (BinOp::Ne, 4),
        Tok::Lt => (BinOp::Lt, 5),
        Tok::Gt => (BinOp::Gt, 5),
        Tok::Le => (BinOp::Le, 5),
        Tok::Ge => (BinOp::Ge, 5),
        // `::` (cons) — Scala's `:`-family precedence sits just below `+`/`-`
        // and is right-associative (handled in `binary`).
        Tok::ColonColon => (BinOp::Cons, 6),
        // `#::` shares `::`'s precedence and right-associativity.
        Tok::HashColonColon => (BinOp::LazyCons, 6),
        Tok::Plus => (BinOp::Add, 7),
        Tok::Minus => (BinOp::Sub, 7),
        Tok::Star => (BinOp::Mul, 8),
        Tok::Slash => (BinOp::Div, 8),
        Tok::Percent => (BinOp::Mod, 8),
        _ => return None,
    })
}

/// The collection constructor an *unqualified* mutable name selects. Only the
/// names that cannot also mean an immutable collection are listed: a bare
/// `Set`/`Map` means the immutable one unless an `import` selector says
/// otherwise (see [`Parser::imported_mutable_ctor`]).
/// The package-path segments a `new scala.collection.mutable.X` may be spelled
/// through. `new` takes a type name, so the prefix is consumed and discarded.
const MUTABLE_PREFIXES: &[&str] = &["scala", "collection", "mutable"];

/// Whether a dotted path names the `scala.collection.mutable` package, in any
/// of the three spellings a program may reach it by.
/// A declared type's BASE name, with any type arguments dropped — `Sh[Int]`
/// answers `Sh`. A `given … with` mixes in the base type, since that is the
/// trait whose members it implements; the arguments are a typing concern this
/// frontend does not model.
/// A `def`'s type-parameter names, and the context bounds written on them — what
/// [`Parser::type_param_clause`] reads out of a `[…]` clause.
type TypeParams = (Vec<String>, Vec<ContextBound>);

/// The `using` parameter a context bound stands for.
struct ContextBound {
    /// The name `Show as s` gives it.
    name: Option<String>,
    /// `Show[A]`, for the bound `A: Show`.
    ty: String,
}

/// The two type arguments of a `Conversion[A, B]`, or `None` for any other
/// type. Split at the TOP-level comma, so `Conversion[List[A], B]` reads
/// correctly.
fn conversion_args(ty: &str) -> Option<(String, String)> {
    let inner = ty.trim().strip_prefix("Conversion")?.trim();
    let inner = inner.strip_prefix('[')?.strip_suffix(']')?;
    let mut depth = 0i32;
    for (i, c) in inner.char_indices() {
        match c {
            '[' => depth += 1,
            ']' => depth -= 1,
            ',' if depth == 0 => {
                return Some((
                    inner[..i].trim().to_string(),
                    inner[i + 1..].trim().to_string(),
                ))
            }
            _ => {}
        }
    }
    None
}

/// The synthetic call `summon[T]` parses to: one argument, the type's name,
/// resolved against the implicit scope by [`crate::compiler`].
pub const SUMMON: &str = "summon$";
/// A call written with type arguments that its implicit clause is resolved
/// against (`decode[User](s)`): the call, then the types' names.
pub const TYPE_APPLY: &str = "typed_call$";
/// The standard library's `Numeric`/`Integral`/`Fractional` instance for a
/// numeric type: two arguments, the type-class name and the type's.
pub const NUMERIC_INSTANCE: &str = "numeric$";
/// The synthetic call an expression WIDENED to `Any` is wrapped in, so the
/// compiler can keep the box of an integer whose static type it knows.
pub const ANY_WIDEN: &str = "any$widen";
/// The value `var x: T = _` starts with.
fn default_value(ty: &str) -> Expr {
    match ty {
        "Int" | "Short" | "Byte" => Expr::Int(0),
        "Long" => Expr::Long(0),
        "Float" => Expr::Float32(0.0),
        "Double" => Expr::Float(0.0),
        "Boolean" => Expr::Bool(false),
        "Char" => Expr::Char('\0'),
        _ => Expr::Null,
    }
}

/// The synthetic call `(e, "T")` an expression of a statically known type `T`
/// is wrapped in where nothing else could name it (`List.empty[Int]`). It
/// evaluates to `e`; only the compiler's type naming reads `T`.
pub const TYPED: &str = "typed$";
/// Whether `e` leaves a type argument of its own type open: `None`, `Nil`,
/// `Left(x)`, `Right(x)`.
fn undertyped(e: &Expr) -> bool {
    match e {
        Expr::Var(n) => matches!(n.as_str(), "None" | "Nil"),
        Expr::Call { name, .. } => matches!(name.as_str(), "Left" | "Right"),
        _ => false,
    }
}

/// The companions whose `empty[T]` a [`TYPED`] wrapper records.
const TYPED_EMPTY_OWNERS: &[&str] = &[
    "List",
    "Vector",
    "Seq",
    "IndexedSeq",
    "Set",
    "Map",
    "Option",
];
/// The synthetic call a NON-literal sequence of proven integral element type
/// is wrapped in where it reaches `C[Any]`: `(seq, box code)`.
pub const ANY_WIDEN_ELEMS: &str = "any$widen_elems";

/// The synthetic call a `given Ordering[C] with { … }` declaration parses to:
/// two arguments, the instance and the element class name, answered by
/// `crate::host::ORD_REG`. It makes the instance `C`'s default ordering.
pub const ORDERING_REG: &str = "ordering$reg";

/// The element type `C` of an `Ordering[C]` type, or `None` for any other type.
pub fn ordering_elem(ty: &str) -> Option<String> {
    let ty: String = ty.chars().filter(|c| !c.is_whitespace()).collect();
    let inner = ty.strip_prefix("Ordering[")?.strip_suffix(']')?;
    (!inner.is_empty() && !inner.contains('[') && !inner.contains(',')).then(|| inner.to_string())
}

/// The synthetic call `classOf[T]` parses to: one argument, the type's source
/// text, answered by `crate::host::CLASS_OF`.
pub const CLASSOF: &str = "classOf$";

fn base_type_name(ty: &str) -> String {
    match ty.find('[') {
        Some(i) => ty[..i].trim().to_string(),
        None => ty.trim().to_string(),
    }
}

fn is_mutable_path(path: &[String]) -> bool {
    matches!(
        path.iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .as_slice(),
        ["mutable"] | ["collection", "mutable"] | ["scala", "collection", "mutable"]
    )
}

/// The dotted segments of a paren-less selection chain — `scala.util` is
/// `["scala", "util"]` — or `None` for anything that is not one. Only
/// zero-argument selections rooted at a bare identifier qualify, which is the
/// shape a package path parses to.
fn path_segments(e: &Expr) -> Option<Vec<&str>> {
    match e {
        Expr::Var(n) => Some(vec![n.as_str()]),
        Expr::Method {
            recv, name, args, ..
        } if args.is_empty() => {
            let mut segs = path_segments(recv)?;
            segs.push(name.as_str());
            Some(segs)
        }
        _ => None,
    }
}

/// Every package path this frontend recognizes, in every spelling a program may
/// reach it by. Used only to tell "this selection is still walking a package"
/// from "this selection names a member of one" — `scala.util` continues the
/// path, `scala.util.Try` ends it.
const PACKAGE_PATHS: &[&[&str]] = &[
    &["scala"],
    &["scala", "math"],
    &["math"],
    &["scala", "util"],
    &["util"],
    &["scala", "util", "control"],
    &["util", "control"],
    &["control"],
    &["scala", "collection"],
    &["collection"],
    &["scala", "collection", "immutable"],
    &["collection", "immutable"],
    &["immutable"],
    &["scala", "collection", "mutable"],
    &["collection", "mutable"],
    &["mutable"],
    &["java"],
    &["java", "lang"],
];

/// The package paths that carry NO members of their own here: what they contain
/// is spelled exactly as the bare name, so the qualifier can be dropped.
///
/// `scala.collection` is one: its `Seq`/`Map`/`Set`/`SortedMap`/… companions
/// are `Delegate`s of the immutable ones, so `scala.collection.Seq(1, 2)` is
/// `List(1, 2)` and `collection.SortedMap(…)` a `TreeMap`, exactly what the
/// bare names build here.
///
/// Deliberately a subset of [`PACKAGE_PATHS`] rather than all of it.
/// `scala.math` and `scala.collection.mutable` are namespaces whose members are
/// NOT their bare spellings — `math.signum(5)` is `1` where a bare `signum` is
/// not defined at all, and `mutable.Set(1)` builds a different collection than
/// `Set(1)` — and both already resolve on their own paths. Dropping their
/// qualifier would silently change which value the program builds.
const PLAIN_PACKAGES: &[&[&str]] = &[
    &["scala"],
    &["scala", "collection"],
    &["collection"],
    &["scala", "util"],
    &["util"],
    &["scala", "util", "control"],
    &["util", "control"],
    &["control"],
    &["scala", "collection", "immutable"],
    &["collection", "immutable"],
    &["immutable"],
];

/// Whether selecting `name` off `e` names a member of a [`PLAIN_PACKAGES`] path
/// — so the selection is the bare `name`.
///
/// Three things must hold, and each rules out a real mis-parse:
///
/// * `e` is one of those paths, and
/// * the path EXTENDED by `name` is not itself a package, or `scala.util` would
///   be read as the member `util` of `scala` and the walk would stop one
///   segment early, and
/// * `name` is capitalized. Everything these packages hold is a type or an
///   object, so this is free here, and it is what keeps a value that happens to
///   be named `util`/`control`/`immutable` answering its own methods: `util.f()`
///   stays a call on `util`.
fn is_plain_member(e: &Expr, name: &str) -> bool {
    if !name.starts_with(char::is_uppercase) {
        return false;
    }
    let Some(segs) = path_segments(e) else {
        return false;
    };
    if !PLAIN_PACKAGES.contains(&segs.as_slice()) {
        return false;
    }
    let mut extended = segs;
    extended.push(name);
    !PACKAGE_PATHS.contains(&extended.as_slice())
}

/// Whether `e` is the `scala.collection.mutable` package path — spelled
/// `mutable`, `collection.mutable` or `scala.collection.mutable`. The compiler's
/// `mutable_module` makes the same test on the lowering side; this one exists so
/// the PARSER can tell a factory call apart from a curried method call.
fn is_mutable_pkg(e: &Expr) -> bool {
    match e {
        Expr::Var(n) => n == "mutable",
        Expr::Method {
            recv, name, args, ..
        } if args.is_empty() && name == "mutable" => {
            matches!(&**recv, Expr::Var(p) if p == "collection")
                || matches!(&**recv, Expr::Method { recv, name, args, .. }
                    if args.is_empty() && name == "collection"
                        && matches!(&**recv, Expr::Var(p) if p == "scala"))
        }
        _ => false,
    }
}

/// Whether a member of that package names a collection FACTORY (`mutable.Set`,
/// `mutable.Queue`, …) rather than something curried.
fn mutable_factory_name(name: &str) -> bool {
    mutable_buffer_ctor(name).is_some() || matches!(name, "Set" | "HashSet" | "Map" | "HashMap")
}

/// The ordered collection a `TreeSet`/`TreeMap`/`SortedSet`/`SortedMap` (or
/// insertion-ordered `ListMap`) factory builds (`scala.collection.immutable`),
/// else `None`.
pub fn sorted_ctor(name: &str) -> Option<&'static str> {
    match name {
        "TreeSet" | "SortedSet" => Some("TreeSet"),
        "TreeMap" | "SortedMap" => Some("TreeMap"),
        "ListMap" => Some("ListMap"),
        _ => None,
    }
}

fn mutable_buffer_ctor(name: &str) -> Option<&'static str> {
    Some(match name {
        "ListBuffer" => "ListBuffer",
        "ArrayBuffer" | "Buffer" => "ArrayBuffer",
        // `Queue`/`Stack`/`ArrayDeque`/`LinkedHash*` also name immutable or
        // package-qualified types, but none of them is in Scala's default scope,
        // so an unqualified use can only have come from a `scala.collection
        // .mutable` import — which is accepted with or without one.
        "Queue" => "Queue",
        "Stack" => "Stack",
        "ArrayDeque" => "ArrayDeque",
        "LinkedHashSet" => "LinkedHashSet",
        "LinkedHashMap" => "LinkedHashMap",
        // `StringBuilder` IS in the default scope (`scala.StringBuilder`), so
        // this spelling is exactly Scala's.
        "StringBuilder" => "StringBuilder",
        _ => return None,
    })
}

/// `Try(e)` as the expression `scala.util.Try` defines it to be:
/// `try Success(e) catch { case t: Throwable => Failure(t) }`.
///
/// `Try` needs no runtime support of its own — its two cases are ordinary
/// built-in case classes (registered beside `Left`/`Right` in the compiler), and
/// its factory is exactly this `try`/`catch`. Expanding it rather than adding a
/// builtin is what makes `e` BY-NAME without a special calling convention: the
/// expression is compiled inside the `try` body, so it is evaluated there and
/// whatever it throws is caught, which is the entire point of the factory.
///
/// The expansion happens in the PARSER so that `crate::resolve` still walks it
/// and gives the `catch` binder a frame slot; expanded after resolve, the binder
/// is unbound and the `catch` silently fails to catch.
///
/// Two deviations, both in `BUGS.md`: Scala's `Try` catches only `NonFatal`
/// throwables and lets a fatal one (`StackOverflowError`, …) propagate, where
/// this catches every `Throwable`; and a program that defines its own `Try`
/// cannot shadow this, the same way it cannot shadow `List(…)`.
fn try_factory(body: &Expr, line: u32) -> Expr {
    let wrap = |ctor: &str, arg: Expr| Stmt {
        line,
        kind: StmtKind::Expr(Expr::Call {
            name: ctor.to_string(),
            args: vec![arg],
            line,
        }),
    };
    Expr::Try {
        body: vec![wrap("Success", body.clone())],
        catches: vec![MatchArm {
            // Not a legal Scala identifier, so nothing in `body` can shadow it
            // or be captured by it.
            pat: Pattern::Typed {
                name: "_$try".to_string(),
                ty: "Throwable".to_string(),
            },
            guard: None,
            body: vec![wrap("Failure", Expr::Var("_$try".to_string()))],
        }],
        finalizer: None,
    }
}

/// What ends a `for`'s enumerator list: the `}` or `)` of its bracket, or — in
/// Scala 3's bracket-less form — the `do`/`yield` keyword.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnumsEnd {
    Brace,
    Paren,
    Keyword,
}

/// `ty` with each `name[A, B]` replaced by the alias's right side `full`, its
/// `params` standing for the arguments.
fn expand_applied_alias(ty: String, name: &str, params: &[String], full: &str) -> String {
    let word = |c: char| c.is_alphanumeric() || c == '_' || c == '$' || c == '.';
    let open = format!("{name}[");
    let (mut out, mut rest) = (String::new(), ty.as_str());
    while let Some(at) = rest.find(&open) {
        let args = &rest[at + open.len()..];
        let mut depth = 1usize;
        let close = args.char_indices().find(|(_, c)| {
            match c {
                '[' | '(' => depth += 1,
                ']' | ')' => depth -= 1,
                _ => {}
            }
            depth == 0
        });
        let given = close.map(|(end, _)| crate::compiler::split_type_args(&args[..end]));
        match (close, given) {
            (Some((end, _)), Some(given))
                if given.len() == params.len() && !rest[..at].ends_with(word) =>
            {
                let subst: Vec<(String, String)> = params
                    .iter()
                    .cloned()
                    .zip(given.into_iter().map(str::to_string))
                    .collect();
                out.push_str(&rest[..at]);
                out.push_str(&crate::compiler::substitute_type(full, &subst));
                rest = &args[end + 1..];
            }
            _ => {
                out.push_str(&rest[..at + open.len()]);
                rest = args;
            }
        }
    }
    out + rest
}

/// The internal call after the declaration of a block's given, `(name, "T")`,
/// from which point the given is in scope. A third argument marks one of the
/// block around a lifted `def`, outside the `def`'s own parameters.
pub const GIVEN_MARK: &str = " given$mark";

pub fn given_mark(name: String, ty: String, outer: bool) -> Stmt {
    let mut args = vec![Expr::Var(name), Expr::Str(ty)];
    args.extend(outer.then_some(Expr::Null));
    Stmt {
        line: 0,
        kind: StmtKind::Expr(Expr::Call {
            name: GIVEN_MARK.to_string(),
            args,
            line: 0,
        }),
    }
}

/// A function literal's parameter: its name and declared type.
type LambdaParam = (String, Option<String>);

/// The prefix of a context function's parameter in the lambda it lowers to; the
/// type the parameter is a given of follows it, `$ctx0:Ctx`.
pub const CONTEXT_PARAM: &str = "$ctx";
/// The internal call marking a context function LITERAL, `c ?=> e`, whose one
/// argument is the plain function `c => e`.
pub const CONTEXT_LITERAL: &str = " context$literal";

/// The parameter types and the result of a context function type
/// (`(A, B) ?=> C`), or `None` for any other type.
pub fn context_function(ty: &str) -> Option<(Vec<String>, &str)> {
    let mut depth = 0usize;
    let at = ty.char_indices().find_map(|(i, c)| {
        match c {
            '[' | '(' => depth += 1,
            ']' | ')' => depth = depth.saturating_sub(1),
            '?' | '=' if depth == 0 => return Some(i),
            _ => {}
        }
        None
    })?;
    let result = ty[at..].strip_prefix(CONTEXT_ARROW)?;
    let from = ty[..at].trim();
    let from = from
        .strip_prefix('(')
        .and_then(|f| f.strip_suffix(')'))
        .unwrap_or(from);
    let types = crate::compiler::split_type_args(from);
    Some((types.into_iter().map(str::to_string).collect(), result))
}

/// The function a value `e` of a context function type stands for: its
/// parameters are givens of `types` inside `e`.
pub fn context_closure(types: &[String], e: Expr) -> Expr {
    let params: Vec<String> = types
        .iter()
        .enumerate()
        .map(|(i, t)| format!("{CONTEXT_PARAM}{i}:{t}"))
        .collect();
    let body = match e {
        // `c ?=> e` names the parameter: it is applied to it.
        Expr::Call {
            name,
            mut args,
            line,
        } if name == CONTEXT_LITERAL => Expr::Method {
            recv: Box::new(args.remove(0)),
            name: "apply".to_string(),
            args: params.iter().cloned().map(Expr::Var).collect(),
            line,
        },
        e => e,
    };
    Expr::Lambda {
        params,
        body: Box::new(body),
        partial: false,
    }
}

/// A function literal, `contextual` when written with `?=>`.
fn function_literal(params: Vec<LambdaParam>, contextual: bool, body: Expr, line: u32) -> Expr {
    let f = typed_lambda(params, body, line);
    if !contextual {
        return f;
    }
    Expr::Call {
        name: CONTEXT_LITERAL.to_string(),
        args: vec![f],
        line,
    }
}

/// `call` with its written type arguments kept (see [`TYPE_APPLY`]).
fn type_applied(call: Expr, targs: Vec<String>, line: u32) -> Expr {
    Expr::Call {
        name: TYPE_APPLY.to_string(),
        args: vec![call, Expr::Str(targs.join(", "))],
        line,
    }
}

/// A function literal from its parameters and body. A parameter whose declared
/// type mentions a numeric one is rebound under that type at the top of the
/// body: the argument is widened the way Scala widens it (`((x: Double) =>
/// x)(2)` is `2.0`) and the body knows the width wherever the function goes.
/// The parameter itself is renamed out of the way (`x` becomes `x$arg`) so the
/// rebinding is an ordinary typed `val` that shadows nothing.
fn typed_lambda(params: Vec<(String, Option<String>)>, body: Expr, line: u32) -> Expr {
    let mut rebinds = Vec::new();
    let names = params
        .into_iter()
        .map(|(name, ty)| match &ty {
            Some(t) if type_words(t).iter().any(|w| NUMERIC.contains(&w.as_str())) => {
                let raw = format!("{name}$arg");
                rebinds.push(Stmt {
                    kind: StmtKind::Local {
                        name,
                        ty,
                        init: Some(Expr::Var(raw.clone())),
                        is_val: true,
                        is_lazy: false,
                    },
                    line,
                });
                raw
            }
            _ => name,
        })
        .collect();
    let body = if rebinds.is_empty() {
        body
    } else {
        match body {
            Expr::Block(stmts) => {
                rebinds.extend(stmts);
                Expr::Block(rebinds)
            }
            other => {
                rebinds.push(Stmt {
                    kind: StmtKind::Expr(other),
                    line,
                });
                Expr::Block(rebinds)
            }
        }
    };
    Expr::Lambda {
        params: names,
        body: Box::new(body),
        partial: false,
    }
}

/// Same-name, same-arity overloads that differ only in parameter TYPE — `def
/// apply(s: String)` next to `def apply(i: Int)`.
///
/// Subroutines here are keyed by name and arity, so each such overload is
/// renamed `name$ov<k>` and a dispatcher takes the original name: a `match` on
/// the tuple of the arguments whose arms test the declared parameter types, so
/// the overload chosen is the one the arguments' run-time types select. Arms
/// whose types are the least specific (`Any`, a type parameter) come last, as
/// overload resolution prefers the most specific applicable method; a value no
/// arm names (an `Int` handed to a lone `Double` overload) falls to the last
/// arm, which is where numeric widening would have sent it.
pub(crate) fn split_overloads(methods: &mut Vec<Func>) {
    let mut groups: Vec<(String, usize)> = Vec::new();
    for m in methods.iter().filter(|m| !m.is_abstract) {
        let key = (m.name.clone(), m.params.len());
        if methods
            .iter()
            .filter(|o| !o.is_abstract && o.name == key.0 && o.params.len() == key.1)
            .count()
            > 1
            && !groups.contains(&key)
        {
            groups.push(key);
        }
    }
    for (name, arity) in groups {
        let is_member = |m: &Func| !m.is_abstract && m.name == name && m.params.len() == arity;
        let mut variants: Vec<Func> = Vec::new();
        let mut rest: Vec<Func> = Vec::new();
        for m in std::mem::take(methods) {
            if is_member(&m) {
                variants.push(m);
            } else {
                rest.push(m);
            }
        }
        let general = |m: &Func| {
            m.sig.iter().any(|p| {
                p.ty.as_deref().map_or(true, |t| {
                    let base = t.split('[').next().unwrap_or(t).trim();
                    base == "Any"
                        || base == "AnyRef"
                        || (base.len() == 1 && base.chars().all(|c| c.is_ascii_uppercase()))
                        || m.type_params.iter().any(|tp| tp == base)
                })
            })
        };
        let mut order: Vec<usize> = (0..variants.len()).collect();
        order.sort_by_key(|&i| general(&variants[i]));
        let line = 0;
        let mut arms = Vec::new();
        for (k, &i) in order.iter().enumerate() {
            let v = &variants[i];
            let pats: Vec<Pattern> = v
                .sig
                .iter()
                .map(|p| match p.ty.as_deref() {
                    Some(t) => Pattern::Typed {
                        name: "_".to_string(),
                        ty: t.to_string(),
                    },
                    None => Pattern::Wildcard,
                })
                .collect();
            let pat = if k + 1 == order.len() {
                Pattern::Wildcard
            } else if pats.len() == 1 {
                pats.into_iter().next().unwrap_or(Pattern::Wildcard)
            } else {
                Pattern::Tuple(pats)
            };
            arms.push(MatchArm {
                pat,
                guard: None,
                body: vec![Stmt {
                    line,
                    kind: StmtKind::Expr(Expr::Call {
                        name: format!("{name}$ov{i}"),
                        args: variants[order[0]]
                            .params
                            .iter()
                            .cloned()
                            .map(Expr::Var)
                            .collect(),
                        line,
                    }),
                }],
            });
        }
        let first = &variants[order[0]];
        let scrut = if first.params.len() == 1 {
            Expr::Var(first.params[0].clone())
        } else {
            Expr::Tuple(first.params.iter().cloned().map(Expr::Var).collect())
        };
        let dispatcher = Func {
            name: name.clone(),
            params: first.params.clone(),
            sig: first
                .sig
                .iter()
                .map(|s| ParamSig {
                    ty: None,
                    default: None,
                    ..s.clone()
                })
                .collect(),
            type_params: Vec::new(),
            ret_ty: None,
            captured: 0,
            body: vec![Stmt {
                line,
                kind: StmtKind::Expr(Expr::Match {
                    scrut: Box::new(scrut),
                    arms,
                }),
            }],
            is_abstract: false,
        };
        // Each overload keeps its own parameter names, so the dispatcher's
        // argument list is re-expressed per variant: the names it calls with
        // are its own, which are positional.
        *methods = rest;
        for (i, mut v) in variants.into_iter().enumerate() {
            v.name = format!("{name}$ov{i}");
            methods.push(v);
        }
        methods.push(dispatcher);
    }
}

/// The synthetic calls an `object E extends Enumeration` lowers to; the
/// compiler maps them onto [`crate::host::ENUM_NEW`] / [`crate::host::ENUM_OP`].
pub(crate) const ENUM_VAL_CALL: &str = "$enumval";
pub(crate) const ENUM_OP_CALL: &str = "$enumop";

/// Lower the body of `object owner extends Enumeration`.
///
/// Each `val A = Value`, `Value(n)`, `Value("s")` or `Value(n, "s")` becomes the
/// creation of an enumeration value with its id and name decided here, in
/// source order, as `Enumeration` decides them at run time: an id is the
/// previous one plus one unless written, and the name is the one written or,
/// failing that, the `val`'s own. `val A, B, C = Value` is one creation per
/// name. Alongside come the inherited members `values`, `withName`, `apply`
/// and `maxId`, as methods of the object.
pub(crate) fn enumeration_members(owner: &str, body: Vec<Stmt>) -> (Vec<Stmt>, Vec<Func>) {
    let mut next_id: i64 = 0;
    let mut out = Vec::with_capacity(body.len());
    // `(id, name)` a `Value`-shaped initializer asks for; `None` when it is not one.
    let shape = |init: &Expr| -> Option<(Option<i64>, Option<String>)> {
        match init {
            Expr::Var(v) if v == "Value" => Some((None, None)),
            Expr::Call { name, args, .. } if name == "Value" => match args.as_slice() {
                [] => Some((None, None)),
                [Expr::Int(n)] => Some((Some(*n), None)),
                [Expr::Str(s)] => Some((None, Some(s.clone()))),
                [Expr::Int(n), Expr::Str(s)] => Some((Some(*n), Some(s.clone()))),
                _ => None,
            },
            _ => None,
        }
    };
    let mut create = |val_name: &str, (id, name): (Option<i64>, Option<String>), line: u32| {
        let id = id.unwrap_or(next_id);
        next_id = id + 1;
        Expr::Call {
            name: ENUM_VAL_CALL.to_string(),
            args: vec![
                Expr::Str(owner.to_string()),
                Expr::Int(id),
                Expr::Str(name.unwrap_or_else(|| val_name.to_string())),
            ],
            line,
        }
    };
    for st in body {
        let line = st.line;
        match st.kind {
            StmtKind::Local {
                is_val,
                is_lazy,
                ty,
                name,
                init: Some(init),
            } if shape(&init).is_some() => {
                let made = create(&name, shape(&init).unwrap_or((None, None)), line);
                out.push(Stmt {
                    line,
                    kind: StmtKind::Local {
                        is_val,
                        is_lazy,
                        ty,
                        name,
                        init: Some(made),
                    },
                });
            }
            StmtKind::Destructure {
                pat: Pattern::Tuple(names),
                init: Expr::Tuple(inits),
            } if names.iter().all(|p| matches!(p, Pattern::Bind(_)))
                && inits.iter().all(|i| shape(i).is_some()) =>
            {
                for (p, init) in names.iter().zip(inits.iter()) {
                    let Pattern::Bind(n) = p else { continue };
                    let made = create(n, shape(init).unwrap_or((None, None)), line);
                    out.push(Stmt {
                        line,
                        kind: StmtKind::Local {
                            is_val: true,
                            is_lazy: false,
                            ty: None,
                            name: n.clone(),
                            init: Some(made),
                        },
                    });
                }
            }
            kind => out.push(Stmt { line, kind }),
        }
    }
    let op = |tag: &str, arg: Expr| Expr::Call {
        name: ENUM_OP_CALL.to_string(),
        args: vec![
            Expr::Str(tag.to_string()),
            Expr::Str(owner.to_string()),
            arg,
        ],
        line: 0,
    };
    let member = |name: &str, params: &[&str], tag: &str, arg: Expr| Func {
        name: name.to_string(),
        params: params.iter().map(|p| p.to_string()).collect(),
        sig: params.iter().map(|_| ParamSig::default()).collect(),
        type_params: Vec::new(),
        ret_ty: None,
        captured: 0,
        body: vec![Stmt {
            line: 0,
            kind: StmtKind::Expr(op(tag, arg)),
        }],
        is_abstract: false,
    };
    let methods = vec![
        member("values", &[], "values", Expr::Null),
        member("maxId", &[], "maxId", Expr::Null),
        member("withName", &["s$"], "withName", Expr::Var("s$".to_string())),
        member("apply", &["i$"], "apply", Expr::Var("i$".to_string())),
    ];
    (out, methods)
}

/// Whether `e` builds a collection whose ORDERING is a `using` parameter of
/// its factory: a `TreeSet`/`TreeMap`/`SortedSet`/`SortedMap` literal or
/// `empty`, and the `PriorityQueue` and mutable sorted ones.
fn ordered_literal(e: &Expr) -> bool {
    const ORDERED: &[&str] = &[
        "TreeSet",
        "TreeMap",
        "SortedSet",
        "SortedMap",
        "PriorityQueue",
    ];
    let named = |n: &str| ORDERED.contains(&n);
    match e {
        Expr::Collection { ctor, .. } => named(ctor.rsplit('.').next().unwrap_or(ctor)),
        Expr::Method { recv, name, .. } => match recv.as_ref() {
            Expr::Var(owner) if name == "empty" => named(owner),
            Expr::Var(pkg) if matches!(pkg.as_str(), "mutable" | "immutable" | "collection") => {
                named(name)
            }
            Expr::Method { name: pkg, .. } if matches!(pkg.as_str(), "mutable" | "immutable") => {
                named(name)
            }
            Expr::Method { name: owner, .. } if name == "empty" => named(owner),
            _ => false,
        },
        _ => false,
    }
}

/// `scala.util.Using(res)(f)` (`wrap_try`) and `Using.resource(res)(f)`,
/// written out as the library's `Using.resource` is: the resource bound once
/// (a `null` one is `NullPointerException: null resource`), `f` applied to it,
/// and `close()` run however `f` ends. When `f` threw, an exception from
/// `close()` does not replace it but is SUPPRESSED by it (or suppresses it,
/// by `Using`'s preference order — see [`USING_SUPPRESS`]); when `f` returned,
/// one from `close()` is what the call throws. Inside `Try(…)` for the first
/// form, where a resource expression that throws is a `Failure` with nothing
/// to close.
fn using_expr(res: Expr, f: Expr, b: String, wrap_try: bool, line: u32) -> Result<Expr, String> {
    let mut stmts = vec![
        binder_stmt(&format!("{b}_r"), res, line),
        binder_stmt(&format!("{b}_f"), f, line),
    ];
    stmts.extend(snippet(
        &format!(
            "if ({b}_r == null) throw new NullPointerException(\"null resource\")
             var {b}_t: Throwable = null
             val {b}_v = try {b}_f({b}_r) catch {{ case {b}_e: Throwable => {b}_t = {b}_e; null }}
             if ({b}_t == null) {{ {b}_r.close(); {b}_v }}
             else {{
               try {b}_r.close() catch {{ case {b}_o: Throwable => {b}_t = {USING_SUPPRESS}({b}_t, {b}_o) }}
               throw {b}_t
             }}"
        ),
        line,
    )?);
    let body = Expr::Block(stmts);
    Ok(if wrap_try {
        try_factory(&body, line)
    } else {
        body
    })
}

/// `scala.util.Using.Manager(op)`, written out as the library's
/// `Manager.manage` is, inside `Try(…)`: `op` runs with a fresh manager (see
/// [`USING_MANAGER`]) that `use(r)` registers resources with; then every
/// resource is closed, the LAST registered first, each close running however
/// the others ended. The first exception — `op`'s, or else the first close's —
/// is what the `Failure` holds, the later ones suppressed into it in
/// `Using`'s preference order.
fn using_manager_expr(op: Expr, b: String, line: u32) -> Result<Expr, String> {
    let mut stmts = vec![binder_stmt(&format!("{b}_op"), op, line)];
    stmts.extend(snippet(
        &format!(
            "val {b}_m = {USING_MANAGER}()
             var {b}_t: Throwable = null
             val {b}_v = try {b}_op({b}_m) catch {{ case {b}_e: Throwable => {b}_t = {b}_e; null }}
             var {b}_rs = {USING_RELEASE}({b}_m)
             while ({b}_rs.nonEmpty) {{
               val {b}_x = {b}_rs.head
               {b}_rs = {b}_rs.tail
               try {b}_x.close() catch {{
                 case {b}_o: Throwable =>
                   {b}_t = if ({b}_t == null) {b}_o else {USING_SUPPRESS}({b}_t, {b}_o)
               }}
             }}
             if ({b}_t != null) throw {b}_t
             {b}_v"
        ),
        line,
    )?);
    Ok(try_factory(&Expr::Block(stmts), line))
}

/// `val name = init`, as a statement.
fn binder_stmt(name: &str, init: Expr, line: u32) -> Stmt {
    Stmt {
        line,
        kind: StmtKind::Local {
            is_val: true,
            is_lazy: false,
            ty: None,
            name: name.to_string(),
            init: Some(init),
        },
    }
}

/// The statements of a desugar written as Scala source, every token placed on
/// `line`. For library code reproduced as the library writes it; `src` must
/// declare nothing but locals.
fn snippet(src: &str, line: u32) -> Result<Vec<Stmt>, String> {
    let mut toks = crate::lexer::lex(&format!("{src}\n}}"))?;
    for t in &mut toks {
        t.line = line;
    }
    let mut p = Parser::new(toks);
    let stmts = p.block()?;
    debug_assert!(p.funcs.is_empty() && p.classes.is_empty() && p.objects.is_empty());
    Ok(stmts)
}
