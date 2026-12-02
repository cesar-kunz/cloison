//! Regular expressions: a parser for ECMAScript's pattern syntax, compiled
//! to instructions ([`Insn`]) that a backtracking interpreter runs over
//! UTF-16 code units (as the strings are).
//!
//! The interpreter keeps its choice points on a stack of its own, with
//! every change to a capture or a register logged there, so backtracking
//! undoes it: a failed match changes no captures, and nothing recurses per
//! character. The tests keep the earlier matcher, which passes
//! continuations over the pattern's tree, as the reference.

/// A compiled regular expression.
pub struct Regex {
    node: Node,
    /// `node` compiled.
    prog: Program,
    /// The interpreter's state, kept from one `exec` to the next (its
    /// stack grown once).
    run: std::cell::RefCell<Run>,
    /// Capture groups, group 0 (the whole match) included.
    pub groups: usize,
    /// The named groups (`(?<name>…)`), with their indices.
    pub names: Vec<(String, usize)>,
    pub global: bool,
    pub ignore_case: bool,
    pub multiline: bool,
    /// `y`: a match only where the search starts (at `lastIndex`).
    pub sticky: bool,
    /// `u`: code points (a surrogate pair is one character).
    pub unicode: bool,
    /// `s`: `.` matches line terminators too.
    pub dot_all: bool,
    /// How units compare (see [`Case`]): as `i` and `u` say, but exactly
    /// where the pattern has an `i` modifier, its nodes then made to match
    /// as their place's case says (see `Parser::fold`).
    fold: Case,
    /// `d`: a match's array has the groups' `indices` too.
    pub has_indices: bool,
    /// `v`: classes are sets, with operations and strings (and the
    /// rest as `u`, whose matching `unicode` says it has).
    pub unicode_sets: bool,
    /// Where a match can start (see [`Starts`]).
    starts: Starts,
    /// A literal every match contains, if any (see [`Needle`]).
    needle: Option<Needle>,
    /// The pattern, if it is just characters (case-sensitive): found by
    /// searching for them, without the interpreter.
    literal: Option<Vec<u16>>,
    /// It begins with `.*` (or `.*?`): a failed attempt at `p` means all
    /// fail up to the next line terminator, which `.*` could have
    /// crossed to (a match at `q` there would be one at `p`).
    dot_star: bool,
    /// The unit of the greedy run without bound that it begins with, if
    /// it does (see [`Regex::lead`]): a failed attempt at `p` means all
    /// fail to the end of the run from `p`.
    lead: Option<Insn>,
    /// What its first units can be, if a match has two or more (see
    /// [`Window`]).
    window: Option<Box<Window>>,
    /// `prog` as native code, compiled at the `native_after()`th exec
    /// (`None` inside: it has instructions that don't compile).
    native: std::cell::OnceCell<Option<Native>>,
    execs: std::cell::Cell<u32>,
    /// The marking it was last found live in, by a `RegExp` object using
    /// it or made with it (as a code's `mark`): `Vm::regexps` drops it
    /// after a full marking that didn't (see `Vm::prune_regexps`).
    pub(crate) mark: std::sync::atomic::AtomicU32,
}

/// A run of characters in the pattern's top-level sequence, so in every
/// match: `exec` tries only where one follows within what the part before
/// it can match.
struct Needle {
    units: Vec<u16>,
    /// The shortest and longest the part before it matches (`None`: no
    /// bound).
    min: usize,
    max: Option<usize>,
}

/// Where a match can start, so `exec` tries only there.
#[derive(Clone, Copy)]
enum Starts {
    /// Anywhere: the pattern may match empty, or begin with a backreference.
    Anywhere,
    /// Where `^` matches (every alternative begins with it).
    Anchored,
    /// At a code unit in `ascii` (bit `c` for `c` < 128), or at any one
    /// past ASCII if `other`; `few` if those are at most four units.
    Units { ascii: u128, other: bool, few: Option<([u16; 4], usize)> },
}

/// What the first units of a match can be: each of the first `len`, as
/// `Starts::Units` has the first (`len` is at most the shortest match's
/// length). `exec` tries only where they all can, and looks at the last
/// first: a unit that none of them can be is one no match crosses. (An
/// address `(?:\d{1,3}\.){3}\d{1,3}` over a log: a place in seven.)
struct Window {
    sets: [(u128, bool); WINDOW],
    len: usize,
}

/// The most units a [`Window`] looks at.
const WINDOW: usize = 8;

impl Window {
    /// How far from `at` the next place is where a match can begin as far
    /// as the window tells (0: at `at`), if there is room for one.
    #[inline]
    fn skip(&self, s: &[u16], at: usize) -> Option<usize> {
        let w = s.get(at..at + self.len)?;
        let has = |k: usize, c: u16| {
            let (ascii, other) = self.sets[k];
            if c < 128 { ascii >> c & 1 != 0 } else { other }
        };
        for k in (0..self.len).rev() {
            let c = w[k];
            if !has(k, c) {
                // The nearest place that has `c` this far in.
                return Some((1..=k).find(|j| has(k - j, c)).unwrap_or(k + 1));
            }
        }
        Some(0)
    }
}

/// The code units a node's non-empty matches can begin with (as in
/// `Starts::Units`), and whether it can match empty (then what follows it
/// can begin a match too); `None` if unknown.
type First = Option<(u128, bool, bool)>;

/// Where each group matched (start, end), if it did.
pub type Captures = Vec<Option<(usize, usize)>>;

#[derive(Debug)]
enum Node {
    Empty,
    Char(u16),
    /// `.`: anything but a line terminator.
    Any,
    /// A class: sorted inclusive ranges, and whether it is negated.
    Class(Vec<(u16, u16)>, bool),
    /// A class's unit that is no surrogate pair's half (`u` mode, where
    /// the input is code points): a lead not followed by a trail, a trail
    /// not preceded by a lead, or any other.
    Alone(Vec<(u16, u16)>, bool),
    /// A surrogate pair whose astral code point is in the sorted inclusive
    /// ranges (`u` mode).
    Astral(Vec<(u32, u32)>),
    /// `^`, `$`, multiline (`m`, or a modifier's) or not.
    Start(bool),
    End(bool),
    /// `\b` (true) or `\B`, with the case where it is (`i` and `u` make
    /// `ſ` and the Kelvin sign word characters).
    Boundary(bool, Case),
    /// A group: capturing (its index) or not.
    Group(Box<Node>, Option<usize>),
    /// `(?=…)` (true) or `(?!…)`; behind (the third), `(?<=…)` or
    /// `(?<!…)`.
    Look(Box<Node>, bool, bool),
    /// A group's match again, compared as the case says where it is.
    BackRef(usize, Case),
    Alt(Vec<Node>),
    Seq(Vec<Node>),
    /// A repetition: minimum, maximum (`u32::MAX`: none), greedy, and the
    /// capture groups inside it (cleared at each iteration).
    Repeat(Box<Node>, u32, u32, bool, std::ops::Range<usize>),
}

/// `u` mode's lone surrogates in atom `n`, where the input is code points:
/// one, as a character or a class's member, matches only alone, not half
/// of a pair (a lead not followed by a trail, a trail not preceded by a
/// lead). (`.` and negated classes match a pair whole already, and an
/// astral character, `\ud83d\ude00` too, is one atom: see `atom`.)
fn code_points(n: Node) -> Node {
    match n {
        // (`Alone`: as a lookahead for no trail after a lead, a lookbehind
        // for no lead before a trail would, but one instruction, which
        // compiles to native code.)
        Node::Char(c @ 0xD800..=0xDFFF) => Node::Alone(vec![(c, c)], false),
        Node::Class(r, false) if r.iter().any(|&(a, b)| a <= TRAILS.1 && b >= LEADS.0) => Node::Alone(r, false),
        // (A class's alternatives; a sequence is an astral character's or a
        // string's, and groups' atoms are done as they are parsed.)
        Node::Alt(v) => Node::Alt(v.into_iter().map(code_points).collect()),
        n => n,
    }
}

const LEADS: (u16, u16) = (0xD800, 0xDBFF);
const TRAILS: (u16, u16) = (0xDC00, 0xDFFF);

impl Parser<'_> {
    /// `[…]` in `v` mode (past the `[`): a set of code points and strings,
    /// its operations done as it is parsed, as the node matching them: its
    /// strings, longest first, then its code points.
    fn class_set(&mut self) -> Result<Node, String> {
        let (set, _) = self.nested_class()?;
        Ok(self.set_node(set))
    }

    /// A node matching set `set`'s strings (longest first) or code points.
    fn set_node(&self, set: ClassSet) -> Node {
        let mut strs: Vec<Vec<u32>> = set.strs.into_iter().collect();
        strs.sort_by_key(|s| std::cmp::Reverse(s.len()));
        let mut alts: Vec<Node> = strs
            .into_iter()
            .map(|s| match s.len() {
                0 => Node::Empty,
                // (A lone surrogate as its code unit, matching alone: see
                // `code_points`.)
                _ => Node::Seq(
                    s.into_iter()
                        .map(|c| char::from_u32(c).map_or(code_points(Node::Char(c as u16)), |c| self.char_here(c)))
                        .collect(),
                ),
            })
            .collect();
        if !set.cps.is_empty() || alts.is_empty() {
            alts.push(self.cp_class_here(set.cps, false));
        }
        if alts.len() == 1 { alts.pop().unwrap() } else { Node::Alt(alts) }
    }

    /// A class's contents and `]` past its `[` (and `^`, negating it): its
    /// set, and whether it may contain strings.
    fn nested_class(&mut self) -> Result<(ClassSet, bool), String> {
        let neg = self.peek() == Some('^');
        if neg {
            self.i += 1;
        }
        // (Nested classes count as groups do: their parsing recurses. So
        // does the thread's stack, as the JS parser checks it.)
        self.depth += 1;
        if self.depth > MAX_NESTING || crate::stack::low() {
            return Err(self.error("Regular expression too large"));
        }
        let contents = self.class_contents();
        self.depth -= 1;
        let (set, may) = contents?;
        if !neg {
            return Ok((set, may));
        }
        if may {
            return Err(self.error("Negated character class may contain strings"));
        }
        Ok((ClassSet::of_ranges(self.set_complement(&set.cps)), false))
    }

    /// The code points not in `cps` (folded if `i` holds here): folding
    /// case, of the code points folding leaves as they are.
    fn set_complement(&self, cps: &[(u32, u32)]) -> Vec<(u32, u32)> {
        let mut cps = complement_points(cps);
        if self.ignore_case {
            cps = intersect_points(&cps, &complement_points(unfolded_points()));
        }
        cps
    }

    /// A union (with ranges), an intersection (`&&`) or a subtraction
    /// (`--`) of operands, up to and past `]`: not two kinds at one level.
    fn class_contents(&mut self) -> Result<(ClassSet, bool), String> {
        if self.peek() == Some(']') {
            self.i += 1;
            return Ok((ClassSet::default(), false));
        }
        let first = self.set_operand()?;
        let op = if self.at("&&") {
            Some('&')
        } else if self.at("--") {
            Some('-')
        } else {
            None
        };
        if let Some(op) = op {
            let (mut acc, mut may) = self.operand_set(first);
            loop {
                if self.peek() == Some(']') {
                    self.i += 1;
                    return Ok((acc, may));
                }
                if !self.at(if op == '&' { "&&" } else { "--" }) {
                    return Err(self.error("Invalid set operation in character class"));
                }
                self.i += 2;
                if op == '&' && self.peek() == Some('&') {
                    return Err(self.error("Invalid set operation in character class"));
                }
                let (s, m) = {
                    let o = self.set_operand()?;
                    self.operand_set(o)
                };
                if op == '&' {
                    acc = acc.intersect(s);
                    may = may && m;
                } else {
                    acc = acc.subtract(s);
                }
            }
        }
        let (mut acc, mut may) = (ClassSet::default(), false);
        let mut cur = first;
        loop {
            match cur {
                Operand::Char(lo) if self.peek() == Some('-') && !self.at("--") => {
                    self.i += 1;
                    let Operand::Char(hi) = self.set_operand()? else {
                        return Err(self.error("Invalid character class"));
                    };
                    if hi < lo {
                        return Err(self.error("Range out of order in character class"));
                    }
                    acc = acc.union(self.maybe_fold(ClassSet::of_ranges(vec![(lo, hi)])));
                }
                o => {
                    let (s, m) = self.operand_set(o);
                    acc = acc.union(s);
                    may |= m;
                }
            }
            if self.peek() == Some(']') {
                self.i += 1;
                return Ok((acc, may));
            }
            if self.at("&&") || self.at("--") {
                return Err(self.error("Invalid set operation in character class"));
            }
            cur = self.set_operand()?;
        }
    }

    fn at(&self, s: &str) -> bool {
        s.chars().enumerate().all(|(k, c)| self.c.get(self.i + k) == Some(&c))
    }

    /// [`cp_class`] of `ranges` where the parser is: with `i` (and `u` or
    /// `v`), with the code points folding together with an astral one of
    /// them ([`fold_closure`]).
    fn cp_class_here(&self, ranges: Vec<(u32, u32)>, neg: bool) -> Node {
        cp_class(if self.case() == Case::Unicode { fold_closure(ranges) } else { ranges }, neg)
    }

    /// Character `c` as an atom where the parser is: with `i` (and `u` or
    /// `v`), one folding together with an astral character is a class of
    /// them ([`astral_folds`]); the others' case the matcher folds.
    fn char_here(&self, c: char) -> Node {
        if self.case() == Case::Unicode && astral_folds().iter().any(|m| m.binary_search(&(c as u32)).is_ok()) {
            cp_class(fold_closure(vec![(c as u32, c as u32)]), false)
        } else {
            char_node(c)
        }
    }

    /// `s` folded if `i` holds here.
    fn maybe_fold(&self, s: ClassSet) -> ClassSet {
        if self.ignore_case { s.folded() } else { s }
    }

    fn operand_set(&self, o: Operand) -> (ClassSet, bool) {
        match o {
            Operand::Char(c) => (self.maybe_fold(ClassSet::of_ranges(vec![(c, c)])), false),
            Operand::Set(s, m) => (s, m),
        }
    }

    /// One operand: a nested class, a class escape, a property (of code
    /// points or strings), `\q{…}`, or a character (escaped or not: not a
    /// syntax character, nor the first of a reserved double punctuator).
    fn set_operand(&mut self) -> Result<Operand, String> {
        let Some(c) = self.peek() else {
            return Err(self.error("Unterminated character class"));
        };
        match c {
            '[' => {
                self.i += 1;
                let (s, m) = self.nested_class()?;
                Ok(Operand::Set(s, m))
            }
            '\\' => {
                let Some(&e) = self.c.get(self.i + 1) else {
                    return Err(self.error("\\ at end of pattern"));
                };
                match e {
                    'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                        self.i += 2;
                        let (r, neg) = self.class_escape(e);
                        let r: Vec<(u32, u32)> = r.into_iter().map(|(lo, hi)| (lo as u32, hi as u32)).collect();
                        let r = if neg { complement_points(&r) } else { r };
                        Ok(Operand::Set(self.maybe_fold(ClassSet::of_ranges(r)), false))
                    }
                    'p' | 'P' => {
                        self.i += 2;
                        let (s, m) = self.set_property(e == 'P')?;
                        Ok(Operand::Set(self.maybe_fold(s), m))
                    }
                    'q' if self.c.get(self.i + 2) == Some(&'{') => {
                        self.i += 3;
                        let (mut set, mut may) = (ClassSet::default(), false);
                        let mut cur: Vec<u32> = Vec::new();
                        loop {
                            match self.peek() {
                                None => return Err(self.error("Invalid escape")),
                                Some('}') | Some('|') => {
                                    let end = self.peek() == Some('}');
                                    self.i += 1;
                                    may |= cur.len() != 1;
                                    set = set.union(ClassSet::of_string(std::mem::take(&mut cur)));
                                    if end {
                                        break;
                                    }
                                }
                                Some(_) => match self.set_operand()? {
                                    Operand::Char(c) => cur.push(c),
                                    Operand::Set(..) => return Err(self.error("Invalid escape")),
                                },
                            }
                        }
                        Ok(Operand::Set(self.maybe_fold(set), may))
                    }
                    'b' => {
                        self.i += 2;
                        Ok(Operand::Char(8))
                    }
                    '&' | '-' | '!' | '#' | '%' | ',' | ':' | ';' | '<' | '=' | '>' | '@' | '`' | '~' => {
                        self.i += 2;
                        Ok(Operand::Char(e as u32))
                    }
                    _ => {
                        self.i += 1;
                        self.check_unicode_escape()?;
                        self.i -= 1;
                        match self.class_atom() {
                            Ok(u) => Ok(Operand::Char(u)),
                            Err(_) => Err(self.error("Invalid escape")),
                        }
                    }
                }
            }
            '(' | ')' | ']' | '{' | '}' | '/' | '-' | '|' => Err(self.error("Invalid character in character class")),
            _ if "&!#$%*+,.:;<=>?@^`~".contains(c) && self.c.get(self.i + 1) == Some(&c) => {
                Err(self.error("Invalid set operation in character class"))
            }
            _ => {
                self.i += 1;
                Ok(Operand::Char(self.point(c)))
            }
        }
    }

    /// `\p{…}` (`\P{…}`, `neg`) at `self.i` past the `p`, in `v` mode: a
    /// property of code points, or of strings (not negated).
    fn set_property(&mut self, neg: bool) -> Result<(ClassSet, bool), String> {
        let name: String = match self.c[self.i..].iter().position(|&c| c == '}') {
            Some(end) if self.peek() == Some('{') => self.c[self.i + 1..self.i + end].iter().collect(),
            _ => String::new(),
        };
        if let Some(set) = string_property(&name) {
            if neg {
                return Err(self.error("Invalid property name"));
            }
            self.i += name.chars().count() + 2;
            return Ok((ClassSet { cps: set.cps.clone(), strs: set.strs.clone() }, true));
        }
        // (`\P`: the complement of the property folded, as a negated
        // class's.)
        let set = ClassSet::of_ranges(self.property(false)?);
        if neg {
            return Ok((ClassSet::of_ranges(self.set_complement(&self.maybe_fold(set).cps)), false));
        }
        Ok((set, false))
    }
}

impl Regex {
    /// Whether `pattern` with `flags` is a valid regular expression (a
    /// literal's early error), as [`Regex::new`] would find, without
    /// compiling it.
    pub fn check(pattern: &str, flags: &str) -> Result<(), String> {
        Regex::check_units(&pattern.encode_utf16().collect::<Vec<_>>(), flags)
    }

    /// [`Regex::check`] of a pattern's code units (a lone surrogate in it
    /// a pattern character), as [`Regex::of_units`] would find.
    pub fn check_units(pattern: &[u16], flags: &str) -> Result<(), String> {
        Regex::parse(pattern, flags).map(|_| ())
    }

    /// `pattern`'s tree, group count and names, `flags` (`g`, `i`, `m`,
    /// `y`, `u` (or `v`), `s`, `d`, `v`, in that order), and whether its
    /// case is explicit in its nodes (an `i` modifier: see `Parser::fold`).
    #[allow(clippy::type_complexity)]
    fn parse(pattern: &[u16], flags: &str) -> Result<(Node, usize, Vec<(String, usize)>, [bool; 8], bool), String> {
        let (mut global, mut ignore_case, mut multiline) = (false, false, false);
        let (mut sticky, mut unicode, mut dot_all, mut has_indices) = (false, false, false, false);
        let mut sets = false;
        for f in flags.chars() {
            let seen = match f {
                'g' => std::mem::replace(&mut global, true),
                'i' => std::mem::replace(&mut ignore_case, true),
                'm' => std::mem::replace(&mut multiline, true),
                'y' => std::mem::replace(&mut sticky, true),
                'u' => std::mem::replace(&mut unicode, true),
                's' => std::mem::replace(&mut dot_all, true),
                'd' => std::mem::replace(&mut has_indices, true),
                'v' => std::mem::replace(&mut sets, true),
                _ => return Err(format!("Invalid flags supplied to RegExp constructor '{flags}'")),
            };
            if seen {
                return Err(format!("Invalid flags supplied to RegExp constructor '{flags}'"));
            }
        }
        if unicode && sets {
            return Err(format!("Invalid flags supplied to RegExp constructor '{flags}'"));
        }
        let unicode = unicode || sets;
        // (The pattern's code points, a lone surrogate's unit noted apart:
        // a pattern character, never the escape `\uD83D` its text would be.)
        let (mut chars, mut lone) = (Vec::with_capacity(pattern.len()), Vec::new());
        for c in char::decode_utf16(pattern.iter().copied()) {
            chars.push(c.unwrap_or_else(|e| {
                lone.push((chars.len(), e.unpaired_surrogate()));
                LONE
            }));
        }
        let (total, names) = count_groups(&chars);
        let explicit = has_case_modifier(&chars);
        let mut p = Parser {
            c: &chars,
            lone: &lone,
            i: 0,
            groups: 1,
            total,
            names,
            declared: Vec::new(),
            unicode,
            sets,
            dot_all,
            ignore_case,
            multiline,
            explicit,
            depth: 0,
            pending: None,
            half: None,
        };
        let node = p.alternation()?;
        if p.i != chars.len() {
            return Err(p.error("Unmatched ')'"));
        }
        Ok((
            node,
            p.groups,
            p.names,
            [global, ignore_case, multiline, sticky, unicode, dot_all, has_indices, sets],
            explicit,
        ))
    }

    /// Compile `pattern` with `flags` (`g`, `i`, `m`, `y`, `u`, `s`).
    pub fn new(pattern: &str, flags: &str) -> Result<Regex, String> {
        Regex::of_units(&pattern.encode_utf16().collect::<Vec<_>>(), flags)
    }

    /// [`Regex::new`] of a pattern's code units (a lone surrogate in it a
    /// pattern character).
    pub fn of_units(pattern: &[u16], flags: &str) -> Result<Regex, String> {
        let (
            node,
            groups,
            names,
            [global, ignore_case, multiline, sticky, unicode, dot_all, has_indices, unicode_sets],
            explicit,
        ) = Regex::parse(pattern, flags)?;
        let fold = Case::of(ignore_case && !explicit, unicode);
        let mut re = Regex {
            node,
            groups,
            names,
            global,
            ignore_case,
            multiline,
            sticky,
            unicode,
            dot_all,
            has_indices,
            unicode_sets,
            fold,
            starts: Starts::Anywhere,
            needle: None,
            prog: Program::default(),
            run: Default::default(),
            literal: None,
            dot_star: false,
            lead: None,
            window: None,
            native: Default::default(),
            execs: Default::default(),
            mark: Default::default(),
        };
        re.prog = Program::compile(&re);
        re.literal = match &re.node {
            _ if re.fold != Case::Exact => None,
            Node::Char(c) => Some(vec![*c]),
            Node::Seq(ns) => ns
                .iter()
                .map(|n| match n {
                    Node::Char(c) => Some(*c),
                    _ => None,
                })
                .collect(),
            _ => None,
        };
        re.starts = re.starts();
        re.needle = re.needle();
        let dot_star = |n: &Node| matches!(n, Node::Repeat(inner, 0, u32::MAX, _, _) if matches!(**inner, Node::Any));
        re.dot_star = match &re.node {
            Node::Seq(ns) => ns.first().is_some_and(dot_star),
            n => dot_star(n),
        };
        re.lead = re.lead();
        re.window = re.window();
        Ok(re)
    }

    fn window(&self) -> Option<Box<Window>> {
        if !matches!(self.starts, Starts::Units { .. }) {
            return None;
        }
        let mut sets = [(0, false); WINDOW];
        // (Nested repetitions can take a walk long for the pattern's size:
        // no window past this many nodes walked.)
        let mut budget = 20_000;
        let ends = self.offsets(&self.node, 1, &mut sets, &mut budget);
        let len = (ends.trailing_zeros() as usize).min(WINDOW);
        (budget > 0 && len >= 2).then(|| Box::new(Window { sets, len }))
    }

    /// The offsets from a match's start where `n` can end, having begun
    /// at one of the offsets `from` (bit `k`: offset `k`; bit `WINDOW`:
    /// that or more), `sets` taking the units it can have at each. Each
    /// offset of `from` adds its own ends and units, whatever the others.
    /// `budget` is the nodes it may still walk: at 0 its result means
    /// nothing.
    fn offsets(&self, n: &Node, from: u16, sets: &mut [(u128, bool); WINDOW], budget: &mut u32) -> u16 {
        if *budget == 0 {
            return from;
        }
        *budget -= 1;
        const ALL: u16 = (1 << (WINDOW + 1)) - 1;
        let later = |m: u16, k: usize| {
            let w = (m as u32) << k;
            (w as u16 & ALL) | if w >> WINDOW != 0 { 1 << WINDOW } else { 0 }
        };
        let mut unit = |(ascii, other): (u128, bool), from: u16| {
            for (k, set) in sets.iter_mut().enumerate() {
                if from >> k & 1 != 0 {
                    *set = (set.0 | ascii, set.1 || other);
                }
            }
        };
        match n {
            Node::Empty | Node::Start(_) | Node::End(_) | Node::Boundary(..) | Node::Look(..) => from,
            Node::Char(_) | Node::Any | Node::Class(..) | Node::Alone(..) => {
                unit(self.first(n).map_or((u128::MAX, true), |(a, o, _)| (a, o)), from);
                later(from, 1)
            }
            Node::Astral(_) => {
                unit((0, true), from | later(from, 1));
                later(from, 2)
            }
            // Any units, from its first offset on.
            Node::BackRef(..) => {
                let all = ALL & !((1 << from.trailing_zeros().min(WINDOW as u32)) - 1);
                unit((u128::MAX, true), all);
                all
            }
            Node::Group(inner, _) => self.offsets(inner, from, sets, budget),
            Node::Seq(nodes) => nodes.iter().fold(from, |m, n| self.offsets(n, m, sets, budget)),
            Node::Alt(alts) => alts.iter().fold(0, |m, n| m | self.offsets(n, from, sets, budget)),
            // (Iterations past the window's size reach no new offset.)
            Node::Repeat(inner, min, max, ..) => {
                let min = (*min).min(WINDOW as u32 + 1);
                let max = (*max).min(min + WINDOW as u32 + 1);
                // The iterations it must make (the same from then on, once
                // one leaves the offsets as they were).
                let mut m = from;
                for _ in 0..min {
                    let next = self.offsets(inner, m, sets, budget);
                    if std::mem::replace(&mut m, next) == next {
                        return m;
                    }
                }
                // Those it may: each from the offsets the one before was
                // the first to reach, until one reaches none.
                let (mut ends, mut new) = (m, m);
                for _ in min..max {
                    let next = self.offsets(inner, new, sets, budget);
                    new = next & !ends;
                    ends |= next;
                    if new == 0 {
                        break;
                    }
                }
                ends
            }
        }
    }

    /// The unit `c` of the greedy run `c*` (`c+`, `c{n,}`) that the pattern
    /// begins with, if at a `c` every match does: the pattern's first
    /// node, or its first alternative's where the others begin with
    /// other units. An attempt at `p` that fails has then tried what
    /// follows the run at each place up to where the run from `p` ends,
    /// and an attempt from a place in between would try some of those
    /// again, to fail as they did: what follows the run matches the same
    /// wherever the attempt began, with no backreference to say where.
    /// (`[\w.]+@…` over a long word otherwise takes time by the square of
    /// its length.)
    fn lead(&self) -> Option<Insn> {
        fn leads(re: &Regex, n: &Node) -> Option<(u128, bool)> {
            match n {
                Node::Repeat(inner, _, u32::MAX, true, _)
                    if matches!(**inner, Node::Char(_) | Node::Any | Node::Class(..)) =>
                {
                    re.first(inner).map(|(a, o, _)| (a, o))
                }
                Node::Group(inner, _) => leads(re, inner),
                Node::Seq(ns) => leads(re, ns.first()?),
                Node::Alt(alts) => {
                    let (a, o) = leads(re, alts.first()?)?;
                    for alt in &alts[1..] {
                        let (a2, o2, empty) = re.first(alt)?;
                        if empty || a & a2 != 0 || o && o2 {
                            return None;
                        }
                    }
                    Some((a, o))
                }
                _ => None,
            }
        }
        let code = &self.prog.code;
        if self.sticky || code.iter().any(|i| matches!(i, Insn::BackRef(..) | Insn::BackRefBack(..))) {
            return None;
        }
        leads(self, &self.node)?;
        // The run's instruction: after the groups' and alternatives'.
        let at = code.iter().position(|i| !matches!(i, Insn::Mark(_) | Insn::Split(_)))?;
        matches!(code[at], Insn::Run { max: u32::MAX, .. }).then(|| code[at + 1])
    }

    /// The longest run of characters in the top-level sequence that match
    /// only themselves (folding case, ASCII but letters): of two or more,
    /// or of one when finding where a match can start is slow otherwise.
    fn needle(&self) -> Option<Needle> {
        let Node::Seq(ns) = &self.node else {
            return None;
        };
        // Folding case, characters that only match themselves: ASCII but
        // letters.
        let ic = self.fold != Case::Exact;
        let fixed = |n: &Node| matches!(n, Node::Char(c) if !ic || *c < 128 && !(*c as u8).is_ascii_alphabetic());
        // One unit will do where finding a start is slow otherwise.
        let one = if matches!(self.starts, Starts::Units { few: Some(_), .. }) { 2 } else { 1 };
        let mut best: Option<(usize, usize)> = None;
        let mut k = 0;
        while k < ns.len() {
            let run = ns[k..].iter().take_while(|n| fixed(n)).count();
            if run >= one && best.is_none_or(|(_, len)| run > len) {
                best = Some((k, run));
            }
            k += run.max(1);
        }
        let (k, len) = best?;
        let units = ns[k..k + len]
            .iter()
            .map(|n| match n {
                Node::Char(c) => *c,
                _ => unreachable!(),
            })
            .collect();
        let (min, max) = seq_width(&ns[..k]);
        Some(Needle { units, min, max })
    }

    fn starts(&self) -> Starts {
        if anchored(&self.node, self.multiline) {
            return Starts::Anchored;
        }
        match self.first(&self.node) {
            Some((ascii, other, false)) => Starts::Units {
                ascii,
                other,
                few: (ascii.count_ones() <= 4 && !other).then(|| {
                    let mut u = [0; 4];
                    let (mut n, mut m) = (0, ascii);
                    while m != 0 {
                        u[n] = m.trailing_zeros() as u16;
                        m &= m - 1;
                        n += 1;
                    }
                    (u, n)
                }),
            },
            _ => Starts::Anywhere,
        }
    }

    /// The first match in `s` at or after `start`: each group's span.
    pub fn exec(&self, s: &[u16], start: usize) -> Option<Captures> {
        let mut caps = Vec::new();
        self.exec_into(s, start, &mut caps).then_some(caps)
    }

    /// [`Regex::exec`] into `caps` (no allocation once it has room):
    /// whether it matched.
    pub fn exec_into(&self, s: &[u16], start: usize, caps: &mut Captures) -> bool {
        caps.clear();
        if let Some(l) = &self.literal {
            if self.sticky {
                if s.get(start..start + l.len()) != Some(&l[..]) {
                    return false;
                }
                caps.push(Some((start, start + l.len())));
                return true;
            }
            let Some(q) = (start <= s.len()).then(|| find(s, l, start)).flatten() else {
                return false;
            };
            caps.push(Some((q, q + l.len())));
            return true;
        }
        if self.native.get().is_none() {
            let n = self.execs.get() + 1;
            self.execs.set(n);
            if n >= native_after() {
                let _ = self.native.set(Native::compile(self));
            }
        }
        let native = self.native.get().and_then(Option::as_ref);
        let mut kept = self.run.try_borrow_mut().ok();
        let mut fresh;
        let run = match kept.as_deref_mut() {
            Some(run) => run,
            None => {
                fresh = Run::default();
                &mut fresh
            }
        };
        run.caps.resize(self.groups, None);
        run.regs.resize(self.prog.nregs, 0);
        // Native code's registers, clean from one attempt to the next (a
        // failed one undoes its changes) unless one bailed.
        let mut clean = false;
        let mut attempt = |at, run: &mut Run| {
            if let Some(n) = native {
                if !clean {
                    n.begin(run);
                    clean = true;
                }
                match n.run(self, s, at, run) {
                    Some(matched) => return matched,
                    None => clean = false,
                }
            }
            let matched = self.prog.run(s, at, run);
            run.grew |= run.stack.capacity() * size_of::<Bt>() > RUN_KEPT;
            matched
        };
        if self.search(s, start, |at| attempt(at, run)).is_none() {
            run.trim();
            return false;
        }
        caps.extend_from_slice(&run.caps);
        run.trim();
        true
    }

    /// Call `attempt` at each position from `start` where a match can
    /// begin, until it finds one: where.
    fn search(&self, s: &[u16], start: usize, mut attempt: impl FnMut(usize) -> bool) -> Option<usize> {
        if self.sticky {
            return (start <= s.len() && attempt(start)).then_some(start);
        }
        let mut at = start;
        // Where the needle next occurs, at or after `at` + its `min`.
        let mut next: Option<usize> = None;
        while at <= s.len() {
            if let Some(nd) = &self.needle {
                let from = at.saturating_add(nd.min);
                if next.is_none_or(|q| q < from) {
                    next = Some(find(s, &nd.units, from)?);
                }
                // A match from before `q` - `max` would need the needle
                // before `q`.
                if let (Some(q), Some(max)) = (next, nd.max) {
                    at = at.max(q.saturating_sub(max));
                }
            }
            // Skip to where a match can start.
            match self.starts {
                Starts::Anywhere => {}
                Starts::Anchored => {
                    let line = |i: usize| i == 0 || self.multiline && is_line_terminator(s[i - 1]);
                    if !line(at) {
                        if !self.multiline {
                            return None;
                        }
                        at += s[at..].iter().position(|&c| is_line_terminator(c))? + 1;
                    }
                }
                Starts::Units { few, ascii, other } => loop {
                    match few {
                        Some((u, n)) => at = find_any(s, &u[..n], at)?,
                        // (The window has the first unit too.)
                        None if self.window.is_some() => {}
                        None => {
                            let can = |c: u16| if c < 128 { ascii >> c & 1 != 0 } else { other };
                            at += s[at..].iter().position(|&c| can(c))?;
                        }
                    }
                    match self.window.as_ref().map(|w| w.skip(s, at)) {
                        None | Some(Some(0)) => break,
                        Some(Some(n)) => at += n,
                        Some(None) => return None,
                    }
                },
            }
            // (`u`: a match begins at a code point, never between a pair's
            // halves, where `lastIndex` advances past both.)
            if self.unicode
                && at > start
                && at < s.len()
                && (0xD800..0xDC00).contains(&s[at - 1])
                && (0xDC00..0xE000).contains(&s[at])
            {
                at += 1;
                continue;
            }
            if attempt(at) {
                return Some(at);
            }
            if let Some(unit) = self.lead {
                at += s[at..].iter().take_while(|&&c| self.prog.unit_matches(unit, c)).count().max(1);
                continue;
            }
            if self.dot_star {
                at += s[at..].iter().position(|&c| is_line_terminator(c))? + 1;
                continue;
            }
            at += 1;
        }
        None
    }

    /// What `n`'s matches can begin with (see [`First`]): ASCII units are
    /// tested as matching does, so with its case folding (which maps no
    /// unit past ASCII to one in it, or back).
    fn first(&self, n: &Node) -> First {
        let ic = self.fold;
        let units = |one: &dyn Fn(u16) -> bool, other: bool| {
            let ascii = (0..128u16).filter(|&c| one(c)).fold(0u128, |m, c| m | 1 << c);
            Some((ascii, other, false))
        };
        match n {
            Node::Empty | Node::Start(_) | Node::End(_) | Node::Boundary(..) | Node::Look(..) => Some((0, false, true)),
            // (Case folding maps no unit past ASCII to one in it, or back,
            // but Unicode's: `ſ` and the Kelvin sign.)
            Node::Char(c) => units(&|x| eq(ic, x, *c), *c >= 128 || ic == Case::Unicode),
            Node::Any => units(&|x| !is_line_terminator(x), true),
            Node::Class(r, neg) | Node::Alone(r, neg) => {
                units(&|x| in_class(ic, r, *neg, x), *neg || r.iter().any(|&(_, hi)| hi >= 128) || ic == Case::Unicode)
            }
            Node::Astral(_) => Some((0, true, false)),
            Node::Group(inner, _) => self.first(inner),
            Node::BackRef(..) => None,
            Node::Repeat(inner, min, ..) => {
                let (a, o, empty) = self.first(inner)?;
                Some((a, o, empty || *min == 0))
            }
            Node::Alt(alts) => alts.iter().try_fold((0, false, false), |(a, o, e), n| {
                let (a2, o2, e2) = self.first(n)?;
                Some((a | a2, o || o2, e || e2))
            }),
            Node::Seq(nodes) => {
                let (mut a, mut o) = (0, false);
                for n in nodes {
                    let (a2, o2, empty) = self.first(n)?;
                    (a, o) = (a | a2, o || o2);
                    if !empty {
                        return Some((a, o, false));
                    }
                }
                Some((a, o, true))
            }
        }
    }
}

/// Where a match of group text `s[a..b]` at `at` ends, compared as `case`
/// says, if it matches. With `u`'s Unicode folding, by code point
/// (BackreferenceMatcher's Canonicalize of each character): a surrogate
/// pair is one, and may fold to a unit (U+1DF95 to `ß`).
fn backref_at(case: Case, s: &[u16], a: usize, b: usize, at: usize) -> Option<usize> {
    if case != Case::Unicode {
        let n = b - a;
        return (at + n <= s.len() && (0..n).all(|d| eq(case, s[at + d], s[a + d]))).then_some(at + n);
    }
    let cp = |i: usize| astral_at(s, i).map_or((s[i] as u32, 1), |c| (c, 2));
    let (mut i, mut j) = (a, at);
    while i < b {
        if j >= s.len() {
            return None;
        }
        let ((x, m), (y, n)) = (cp(i), cp(j));
        if x != y && fold_point(x) != fold_point(y) {
            return None;
        }
        (i, j) = (i + m, j + n);
    }
    Some(j)
}

/// [`backref_at`] backwards (in a lookbehind): where a match of group
/// text `s[a..b]` ending at `at` starts, if it matches.
fn backref_before(case: Case, s: &[u16], a: usize, b: usize, at: usize) -> Option<usize> {
    if case != Case::Unicode {
        let n = b - a;
        return (n <= at && (0..n).all(|d| eq(case, s[at - n + d], s[a + d]))).then(|| at - n);
    }
    let cp = |i: usize| match i.checked_sub(2).and_then(|k| astral_at(s, k)) {
        Some(c) => (c, 2),
        None => (s[i - 1] as u32, 1),
    };
    let (mut i, mut j) = (b, at);
    while i > a {
        if j == 0 {
            return None;
        }
        let ((x, m), (y, n)) = (cp(i), cp(j));
        if x != y && fold_point(x) != fold_point(y) {
            return None;
        }
        (i, j) = (i - m, j - n);
    }
    Some(j)
}

/// Whether `a` matches `b`, folding case if `ic`.
fn eq(ic: Case, a: u16, b: u16) -> bool {
    a == b || (ic != Case::Exact && ic.canon(a) == ic.canon(b))
}

/// How case compares: exactly, folded as without `u` (`i`), or by Unicode
/// simple case folding (`i` and `u`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Case {
    #[default]
    Exact,
    Fold,
    Unicode,
}

impl Case {
    /// How `i` (`ignore_case`) folds, with `u` or `v` (`unicode`) or not.
    fn of(ignore_case: bool, unicode: bool) -> Case {
        match (ignore_case, unicode) {
            (false, _) => Case::Exact,
            (true, false) => Case::Fold,
            (true, true) => Case::Unicode,
        }
    }

    /// `c`'s form, the same for units that match each other.
    fn canon(self, c: u16) -> u16 {
        match self {
            Case::Exact => c,
            Case::Fold => canonical(c),
            Case::Unicode => simple_fold(c),
        }
    }

    /// Whether `c` is a word character (`\b`): with `u` and `i`, `ſ` and
    /// the Kelvin sign too, which fold to `s` and `k`.
    fn word(self, c: u16) -> bool {
        is_word(c) || self == Case::Unicode && matches!(c, 0x017F | 0x212A)
    }
}

/// `c`'s simple case folding (CaseFolding.txt's C and S, a unit's; see
/// [`fold_point`]). A unit of the BMP folds to one too.
fn simple_fold(c: u16) -> u16 {
    if c < 0x80 {
        return (c as u8).to_ascii_lowercase() as u16;
    }
    fold_point(c as u32) as u16
}

/// Whether `c` is in the class of `ranges` (negated if `neg`), folding
/// case if `ic`.
fn in_class(ic: Case, ranges: &[(u16, u16)], neg: bool, c: u16) -> bool {
    in_class_of(ic, ranges, false, None, neg, c)
}

/// Whether unit `c` is in `ranges`: sorted inclusive ranges, `merged`
/// (none overlapping or adjacent: a program's classes, see
/// `Program::classes`) looked up by bisection when there are many (a
/// complement with `i` and `v`, of the code points folding to themselves,
/// has hundreds: #10's pattern spent 72% of its time scanning them).
#[inline]
fn has_unit(ranges: &[(u16, u16)], merged: bool, c: u16) -> bool {
    if !merged || ranges.len() < 16 {
        return ranges.iter().any(|&(lo, hi)| lo <= c && c <= hi);
    }
    let k = ranges.partition_point(|&(lo, _)| lo <= c);
    k > 0 && c <= ranges[k - 1].1
}

/// [`in_class`], with `ranges` `merged` (see [`has_unit`]), and whether
/// they are a [`long_class`] if known (a program's class without folds:
/// summing hundreds of ranges' lengths at each test was most of what was
/// left of #10's pattern).
fn in_class_of(ic: Case, ranges: &[(u16, u16)], merged: bool, long: Option<bool>, neg: bool, c: u16) -> bool {
    let has = |c: u16| has_unit(ranges, merged, c);
    let mut r = has(c);
    if !r && ic != Case::Exact {
        let u = ic.canon(c);
        r = has(u)
            || if long.unwrap_or_else(|| long_class(ranges)) {
                let groups = case_groups(ic);
                let from = groups.partition_point(|p| p.0 < u);
                groups[from..].iter().take_while(|p| p.0 == u).any(|p| has(p.1))
            } else {
                ranges.iter().any(|&(lo, hi)| (lo..=hi).any(|x| ic.canon(x) == u))
            };
    }
    r != neg
}

/// Whether `ranges` have 512 units or more: [`in_class`] finds a unit's
/// equivalents in them through [`case_groups`] (made once, at the cost of
/// folding every unit) rather than by folding each of theirs.
fn long_class(ranges: &[(u16, u16)]) -> bool {
    ranges.iter().map(|&(lo, hi)| (lo..=hi).len()).sum::<usize>() >= 512
}

/// The forms of the units of `ranges`, sorted, for [`in_class_folded`];
/// none if not folding case, and `None` for a [`long_class`], which
/// [`in_class`] tests through the units' equivalents instead (folding each
/// unit of a long class costs more than most of its tests).
fn class_folds(ic: Case, ranges: &[(u16, u16)]) -> Option<Vec<u16>> {
    if ic == Case::Exact {
        return Some(Vec::new());
    }
    if long_class(ranges) {
        return None;
    }
    let mut f: Vec<u16> = ranges.iter().flat_map(|&(lo, hi)| lo..=hi).map(|x| ic.canon(x)).collect();
    f.sort_unstable();
    f.dedup();
    Some(f)
}

/// [`in_class`], with `folds` the class's [`class_folds`].
fn in_class_folded(ic: Case, ranges: &[(u16, u16)], folds: &[u16], neg: bool, c: u16) -> bool {
    let has = |c: u16| has_unit(ranges, true, c);
    let mut r = has(c);
    if !r && ic != Case::Exact {
        let u = ic.canon(c);
        r = has(u) || folds.binary_search(&u).is_ok();
    }
    r != neg
}

/// Sorted inclusive ranges `r`, overlapping and adjacent ones merged.
fn merge_units(r: &[(u16, u16)]) -> Vec<(u16, u16)> {
    merge(r.iter().map(|&(lo, hi)| (lo as u32, hi as u32)).collect())
        .into_iter()
        .map(|(lo, hi)| (lo as u16, hi as u16))
        .collect()
}

/// The first of `units` (none to four) in `s` at or after `from`.
fn find_any(s: &[u16], units: &[u16], from: usize) -> Option<usize> {
    // A pattern that starts with an empty class (`/[]a/`) has no first unit
    // and matches nowhere.
    if units.is_empty() {
        return None;
    }
    #[cfg_attr(not(target_arch = "x86_64"), allow(unused_mut))]
    let mut at = from;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use core::arch::x86_64::*;
        let k = |i: usize| _mm_set1_epi16(units[i.min(units.len() - 1)] as i16);
        let (u0, u1, u2, u3) = (k(0), k(1), k(2), k(3));
        let p = s.as_ptr();
        while at + 8 <= s.len() {
            let a = _mm_loadu_si128(p.add(at).cast());
            let eq = _mm_or_si128(
                _mm_or_si128(_mm_cmpeq_epi16(a, u0), _mm_cmpeq_epi16(a, u1)),
                _mm_or_si128(_mm_cmpeq_epi16(a, u2), _mm_cmpeq_epi16(a, u3)),
            );
            let m = _mm_movemask_epi8(eq) as u32;
            if m != 0 {
                return Some(at + (m.trailing_zeros() / 2) as usize);
            }
            at += 8;
        }
    }
    (at..s.len()).find(|&i| units.contains(&s[i]))
}

/// The first `needle` in `s` at or after `from`: candidates where its
/// first and last units both occur, eight positions at a time.
pub(crate) fn find(s: &[u16], needle: &[u16], from: usize) -> Option<usize> {
    let n = needle.len();
    if n == 0 {
        return (from <= s.len()).then_some(from);
    }
    if from + n > s.len() {
        return None;
    }
    let last = s.len() - n;
    let mut at = from;
    #[cfg(target_arch = "x86_64")]
    unsafe {
        use core::arch::x86_64::*;
        let f = _mm_set1_epi16(needle[0] as i16);
        let l = _mm_set1_epi16(needle[n - 1] as i16);
        let p = s.as_ptr();
        while at + 8 <= last + 1 {
            let a = _mm_loadu_si128(p.add(at).cast());
            let b = _mm_loadu_si128(p.add(at + n - 1).cast());
            let eq = _mm_and_si128(_mm_cmpeq_epi16(a, f), _mm_cmpeq_epi16(b, l));
            let mut m = _mm_movemask_epi8(eq) as u32 & 0x5555;
            while m != 0 {
                let i = at + (m.trailing_zeros() / 2) as usize;
                if n <= 2 || s[i + 1..i + n - 1] == needle[1..n - 1] {
                    return Some(i);
                }
                m &= m - 1;
            }
            at += 8;
        }
    }
    while at <= last {
        if s[at] == needle[0] && s[at..at + n] == *needle {
            return Some(at);
        }
        at += 1;
    }
    None
}

/// The shortest and longest `n` matches (`None`: no bound).
fn width(n: &Node) -> (usize, Option<usize>) {
    match n {
        Node::Empty | Node::Start(_) | Node::End(_) | Node::Boundary(..) | Node::Look(..) => (0, Some(0)),
        Node::Char(_) | Node::Any | Node::Class(..) | Node::Alone(..) => (1, Some(1)),
        Node::Astral(_) => (2, Some(2)),
        Node::Group(inner, _) => width(inner),
        Node::BackRef(..) => (0, None),
        Node::Alt(alts) => alts
            .iter()
            .map(width)
            .fold((usize::MAX, Some(0)), |(a, b), (c, d)| (a.min(c), b.zip(d).map(|(b, d)| b.max(d)))),
        Node::Seq(nodes) => seq_width(nodes),
        Node::Repeat(inner, min, max, ..) => {
            let (c, d) = width(inner);
            let hi = match (d, *max) {
                (Some(0), _) => Some(0),
                (_, u32::MAX) => None,
                (d, max) => d.map(|d| d.saturating_mul(max as usize)),
            };
            (c.saturating_mul(*min as usize), hi)
        }
    }
}

fn seq_width(nodes: &[Node]) -> (usize, Option<usize>) {
    nodes
        .iter()
        .map(width)
        .fold((0, Some(0)), |(a, b), (c, d)| (a.saturating_add(c), b.zip(d).map(|(b, d)| b.saturating_add(d))))
}

/// Whether every match of `n` begins where `^` matches (multiline as
/// `multiline` says: the pattern's).
fn anchored(n: &Node, multiline: bool) -> bool {
    let anchored = |n: &Node| anchored(n, multiline);
    match n {
        Node::Start(m) => *m == multiline,
        Node::Group(inner, _) => anchored(inner),
        Node::Seq(nodes) => nodes.first().is_some_and(anchored),
        Node::Alt(alts) => alts.iter().all(anchored),
        _ => false,
    }
}

/// The number of capturing groups (for telling `\N` backreferences).
/// The capture groups in pattern `c`, and the named ones (with their
/// indices).
fn count_groups(c: &[char]) -> (usize, Vec<(String, usize)>) {
    let (mut n, mut i, mut class) = (0, 0, false);
    let mut names = Vec::new();
    while i < c.len() {
        match c[i] {
            '\\' => i += 1,
            '[' => class = true,
            ']' => class = false,
            '(' if !class && c.get(i + 1) != Some(&'?') => n += 1,
            // `(?<name>`, not `(?<=` or `(?<!`.
            '(' if !class && c[i + 1..].starts_with(&['?', '<']) && !matches!(c.get(i + 3), Some('=' | '!')) => {
                n += 1;
                // (One that isn't a name fails to parse later.)
                let name = match group_name_at(c, i + 3) {
                    Some((name, _)) => name,
                    None => c[i + 3..].iter().take_while(|&&ch| ch != '>').collect(),
                };
                names.push((name, n));
            }
            _ => {}
        }
        i += 1;
    }
    (n, names)
}

/// The group name (RegExpIdentifierName, ES2025 22.2.1) at `c[i..]`, up
/// to its `>`: the name, its `\uXXXX`, `\u{X…}` and escaped surrogate
/// pairs decoded (in every mode), and the index past the `>`; `None` if
/// there is none, or a code point isn't ID_Start (first) or ID_Continue
/// (`$`, `_`, ZWNJ and ZWJ too).
fn group_name_at(c: &[char], mut i: usize) -> Option<(String, usize)> {
    let hex = |c: &[char], at: usize, n: usize| -> Option<u32> {
        let digits = c.get(at..at + n)?;
        digits.iter().try_fold(0u32, |v, d| Some(v * 16 + d.to_digit(16)?))
    };
    let mut name = String::new();
    loop {
        let ch = *c.get(i)?;
        if ch == '>' {
            break;
        }
        let cp = if ch == '\\' {
            if c.get(i + 1) != Some(&'u') {
                return None;
            }
            i += 2;
            let (mut u, four) = if c.get(i) == Some(&'{') {
                let n = c[i + 1..].iter().position(|&d| d == '}')?;
                // (Any number of leading zeros: CodePoint's value, at most
                // 0x10FFFF, past which the fold stops.)
                let v = if n == 0 {
                    None
                } else {
                    c[i + 1..i + 1 + n]
                        .iter()
                        .try_fold(0u32, |v, d| Some(v * 16 + d.to_digit(16)?).filter(|&v| v <= 0x10FFFF))
                }?;
                i += n + 2;
                (v, false)
            } else {
                let v = hex(c, i, 4)?;
                i += 4;
                (v, true)
            };
            // (A four-digit lead surrogate's escape and a trail's: their
            // pair, RegExpIdentifierCodePoint's `u HexLeadSurrogate \u
            // HexTrailSurrogate`; a braced one is a lone surrogate.)
            if four
                && (0xD800..0xDC00).contains(&u)
                && c.get(i) == Some(&'\\')
                && c.get(i + 1) == Some(&'u')
                && let Some(t) = hex(c, i + 2, 4).filter(|t| (0xDC00..0xE000).contains(t))
            {
                u = 0x10000 + ((u - 0xD800) << 10) + (t - 0xDC00);
                i += 6;
            }
            char::from_u32(u)?
        } else {
            i += 1;
            ch
        };
        let ok = if name.is_empty() {
            cp == '$' || cp == '_' || has_property("ID_Start", cp)
        } else {
            matches!(cp, '$' | '\u{200C}' | '\u{200D}') || has_property("ID_Continue", cp)
        };
        if !ok {
            return None;
        }
        name.push(cp);
    }
    (!name.is_empty()).then_some((name, i + 1))
}

/// Whether `c` has Unicode property `name` (one of `unicode_props`').
fn has_property(name: &str, c: char) -> bool {
    property_set(name).is_some_and(|set| in_set(set, c))
}

/// The code points of Unicode property `name` (one of `unicode_props`'),
/// as sorted inclusive ranges.
pub(crate) fn property_set(name: &str) -> Option<&'static [(u32, u32)]> {
    let names = &crate::unicode_props::NAMES;
    let k = names.binary_search_by(|(n, _)| (*n).cmp(name)).ok()?;
    Some(crate::unicode_props::SETS[names[k].1 as usize])
}

/// Whether `c` is in `set`, sorted inclusive ranges.
pub(crate) fn in_set(set: &[(u32, u32)], c: char) -> bool {
    let c = c as u32;
    let k = set.partition_point(|&(_, hi)| hi < c);
    set.get(k).is_some_and(|&(lo, _)| lo <= c)
}

/// Whether pattern `c` has a modifier group that sets or clears `i`
/// (`(?i:…)`, `(?-i:…)`, …): its case is then made explicit in its nodes.
fn has_case_modifier(c: &[char]) -> bool {
    let (mut i, mut class) = (0, false);
    while i < c.len() {
        match c[i] {
            '\\' => i += 1,
            '[' => class = true,
            ']' => class = false,
            '(' if !class && c.get(i + 1) == Some(&'?') => {
                let flags: Vec<char> = c[i + 2..].iter().copied().take_while(|ch| "ims-".contains(*ch)).collect();
                if c.get(i + 2 + flags.len()) == Some(&':') && flags.contains(&'i') {
                    return true;
                }
            }
            _ => {}
        }
        i += 1;
    }
    false
}

/// Each unit's equivalents under case `case` (the units of the same
/// canonical form), by canonical form; made once for each folding.
fn case_members(case: Case) -> &'static std::collections::HashMap<u16, Vec<u16>> {
    use std::sync::OnceLock;
    static FOLD: OnceLock<std::collections::HashMap<u16, Vec<u16>>> = OnceLock::new();
    static UNICODE: OnceLock<std::collections::HashMap<u16, Vec<u16>>> = OnceLock::new();
    let cell = if case == Case::Unicode { &UNICODE } else { &FOLD };
    cell.get_or_init(|| {
        let mut m: std::collections::HashMap<u16, Vec<u16>> = std::collections::HashMap::new();
        for c in 0..=0xFFFFu16 {
            let k = case.canon(c);
            if k != c {
                m.entry(k).or_insert_with(|| vec![k]).push(c);
            }
        }
        m
    })
}

/// The canonical forms of [`case_members`] with each of their units,
/// sorted: a form's equivalents are a slice.
fn case_groups(case: Case) -> &'static [(u16, u16)] {
    use std::sync::OnceLock;
    static FOLD: OnceLock<Vec<(u16, u16)>> = OnceLock::new();
    static UNICODE: OnceLock<Vec<(u16, u16)>> = OnceLock::new();
    let cell = if case == Case::Unicode { &UNICODE } else { &FOLD };
    cell.get_or_init(|| {
        let mut v: Vec<(u16, u16)> =
            case_members(case).iter().flat_map(|(&k, ms)| ms.iter().map(move |&x| (k, x))).collect();
        v.sort_unstable();
        v.dedup();
        v
    })
}

/// The units of `ranges` with every unit that matches one of them folding
/// case as `case` does, as sorted inclusive ranges.
fn fold_ranges(ranges: &[(u16, u16)], case: Case) -> Vec<(u16, u16)> {
    let members = case_members(case);
    let mut units: Vec<u16> = Vec::new();
    for &(a, b) in ranges {
        for c in a..=b {
            units.push(c);
            if let Some(ms) = members.get(&case.canon(c)) {
                units.extend_from_slice(ms);
            }
        }
    }
    units.sort_unstable();
    units.dedup();
    let mut out: Vec<(u16, u16)> = Vec::new();
    for u in units {
        match out.last_mut() {
            Some((_, hi)) if *hi as u32 + 1 == u as u32 => *hi = u,
            _ => out.push((u, u)),
        }
    }
    out
}

struct Parser<'a> {
    /// The pattern's code points, [`LONE`] for a lone surrogate.
    c: &'a [char],
    /// The lone surrogates' positions in `c` and units, in order.
    lone: &'a [(usize, u16)],
    i: usize,
    /// The next capturing group's index.
    groups: usize,
    total: usize,
    /// The named groups (all of them, found first).
    names: Vec<(String, usize)>,
    /// The names of the groups so far that may participate in a match
    /// together with one here (not those in another alternative).
    declared: Vec<String>,
    unicode: bool,
    /// `v` mode: classes are sets (see `Parser::class_set`).
    sets: bool,
    /// `s`, `i` and `m` where the parser is: the flags', or a modifier
    /// group's around it.
    dot_all: bool,
    ignore_case: bool,
    multiline: bool,
    /// Whether case is explicit in the nodes (the pattern has an `i`
    /// modifier): where `ignore_case` holds, characters and classes are
    /// made classes of every unit they match, and matching is exact.
    explicit: bool,
    /// Groups (and `v` mode's nested classes) open around the current
    /// position (up to [`MAX_NESTING`]).
    depth: usize,
    /// An error a class's member found (see `Parser::class_atom`).
    pending: Option<String>,
    /// Outside `u` mode, the trail of the astral character at `i`, whose
    /// lead was the last atom or class member: the next one (see
    /// `Parser::lead_unit`).
    half: Option<u16>,
}

/// A lone surrogate's place in a pattern's code points (`Parser::c`), its
/// unit in `Parser::lone`: no syntax character, so parsed as a pattern
/// character (a real U+FFFD told apart by its position).
const LONE: char = '\u{FFFD}';

/// The deepest groups may nest: the parser, and the passes over the tree
/// after it, recurse once per level, on the native stack.
const MAX_NESTING: usize = 500;

impl Parser<'_> {
    /// How case compares where the parser is.
    fn case(&self) -> Case {
        Case::of(self.ignore_case, self.unicode)
    }

    /// `\d`, `\w`, `\s` and their negations where the parser is: with `i`
    /// and `u`, `\w`'s characters are those that fold to one of its units,
    /// `ſ` and the Kelvin sign too, which `\W` (and so `[\W]`) excludes.
    fn class_escape(&self, e: char) -> (Vec<(u16, u16)>, bool) {
        let (mut r, neg) = class_escape(e);
        if e.eq_ignore_ascii_case(&'w') && self.case() == Case::Unicode {
            r.extend([(0x017F, 0x017F), (0x212A, 0x212A)]);
            r.sort();
        }
        (r, neg)
    }

    /// Atom `n` as it matches where the parser is, case made explicit (see
    /// `explicit`): a character or a class (within a class's or an
    /// escape's alternatives) as a class of the units it matches.
    fn fold(&self, n: Node) -> Node {
        if !self.explicit || !self.ignore_case {
            return n;
        }
        let case = self.case();
        match n {
            Node::Char(c) => {
                let r = fold_ranges(&[(c, c)], case);
                if r == [(c, c)] { Node::Char(c) } else { Node::Class(r, false) }
            }
            Node::Class(r, neg) => Node::Class(fold_ranges(&r, case), neg),
            Node::Alone(r, neg) => Node::Alone(fold_ranges(&r, case), neg),
            Node::Alt(v) => Node::Alt(v.into_iter().map(|n| self.fold(n)).collect()),
            Node::Seq(v) => Node::Seq(v.into_iter().map(|n| self.fold(n)).collect()),
            n => n,
        }
    }

    fn peek(&self) -> Option<char> {
        self.c.get(self.i).copied()
    }

    /// The unit of the lone surrogate at `k`, if one is there.
    fn lone_at(&self, k: usize) -> Option<u16> {
        if self.lone.is_empty() || self.c.get(k) != Some(&LONE) {
            return None;
        }
        self.lone.binary_search_by_key(&k, |&(at, _)| at).ok().map(|n| self.lone[n].1)
    }

    /// Character `c`, just consumed, as a code point (a lone surrogate's
    /// unit).
    fn point(&self, c: char) -> u32 {
        self.lone_at(self.i - 1).map_or(c as u32, |u| u as u32)
    }

    fn error(&self, m: &str) -> String {
        let mut src = String::new();
        for (k, &c) in self.c.iter().enumerate() {
            match self.lone_at(k) {
                Some(u) => src.push_str(&format!("\\u{u:04X}")),
                None => src.push(c),
            }
        }
        format!("Invalid regular expression: /{src}/: {m}")
    }

    fn alternation(&mut self) -> Result<Node, String> {
        // (A name may repeat in another alternative: its groups' names are
        // out of the others', and all of them past it.)
        let base = self.declared.len();
        let mut alts = vec![self.sequence()?];
        let mut names = self.declared.split_off(base);
        while self.peek() == Some('|') {
            self.i += 1;
            alts.push(self.sequence()?);
            names.append(&mut self.declared.split_off(base));
        }
        self.declared.append(&mut names);
        Ok(if alts.len() == 1 { alts.pop().unwrap() } else { Node::Alt(alts) })
    }

    fn sequence(&mut self) -> Result<Node, String> {
        let mut seq = Vec::new();
        while let Some(c) = self.peek() {
            if c == '|' || c == ')' {
                break;
            }
            let first = self.groups;
            let atom = self.atom()?;
            let atom = self.quantifier(atom, first..self.groups)?;
            seq.push(atom);
        }
        Ok(match seq.len() {
            0 => Node::Empty,
            1 => seq.pop().unwrap(),
            _ => Node::Seq(seq),
        })
    }

    fn quantifier(&mut self, atom: Node, groups: std::ops::Range<usize>) -> Result<Node, String> {
        let (min, max) = match self.peek() {
            Some('*') => (0, u32::MAX),
            Some('+') => (1, u32::MAX),
            Some('?') => (0, 1),
            // (`braces` consumes it.)
            Some('{') => match self.braces() {
                Some(r) => {
                    self.i -= 1;
                    r
                }
                None => return Ok(atom),
            },
            _ => return Ok(atom),
        };
        self.i += 1;
        if min > max {
            return Err(self.error("numbers out of order in {} quantifier"));
        }
        // (A lookahead may be, outside `u` mode: Annex B; a lookbehind never.)
        if matches!(atom, Node::Start(_) | Node::End(_) | Node::Boundary(..))
            || matches!(atom, Node::Look(_, _, behind) if self.unicode || behind)
        {
            return Err(self.error("Nothing to repeat"));
        }
        let greedy = if self.peek() == Some('?') {
            self.i += 1;
            false
        } else {
            true
        };
        Ok(Node::Repeat(Box::new(atom), min, max, greedy, groups))
    }

    /// `{n}`, `{n,}`, `{n,m}` at `{` (consumed if it is one; else `{` is
    /// a literal).
    fn braces(&mut self) -> Option<(u32, u32)> {
        let start = self.i;
        let num = |p: &mut Self| {
            let s = p.i;
            while p.peek().is_some_and(|c| c.is_ascii_digit()) {
                p.i += 1;
            }
            (p.i > s).then(|| p.c[s..p.i].iter().collect::<String>().parse::<u32>().unwrap_or(u32::MAX))
        };
        self.i += 1;
        let r = (|| {
            let min = num(self)?;
            let max = if self.peek() == Some(',') {
                self.i += 1;
                num(self).unwrap_or(u32::MAX)
            } else {
                min
            };
            (self.peek() == Some('}')).then(|| {
                self.i += 1;
                (min, max)
            })
        })();
        if r.is_none() {
            self.i = start;
        }
        r
    }

    fn atom(&mut self) -> Result<Node, String> {
        let n = self.atom_node()?;
        let n = self.fold(n);
        Ok(if self.unicode { code_points(n) } else { n })
    }

    /// `(?ims-ims:` past `(`: the flags it sets and clears, consumed, if
    /// it is one (an early error if a flag repeats or none is given).
    fn modifiers(&mut self) -> Result<Option<([bool; 3], [bool; 3])>, String> {
        if self.peek() != Some('?') || !self.c.get(self.i + 1).is_some_and(|c| "ims-".contains(*c)) {
            return Ok(None);
        }
        let mut j = self.i + 1;
        let (mut add, mut remove) = ([false; 3], [false; 3]);
        let (mut adding, mut any) = (true, false);
        loop {
            let Some(&c) = self.c.get(j) else { return Err(self.error("Invalid group")) };
            j += 1;
            let k = match c {
                ':' => break,
                '-' if adding => {
                    adding = false;
                    continue;
                }
                'i' => 0,
                'm' => 1,
                's' => 2,
                _ => return Err(self.error("Invalid group")),
            };
            if add[k] || remove[k] {
                return Err(self.error("Repeated flag in modifiers"));
            }
            if adding {
                add[k] = true
            } else {
                remove[k] = true
            }
            any = true;
        }
        if !any {
            return Err(self.error("Invalid group"));
        }
        self.i = j;
        Ok(Some((add, remove)))
    }

    fn atom_node(&mut self) -> Result<Node, String> {
        if let Some(t) = self.half.take() {
            self.i += 1;
            return Ok(Node::Char(t));
        }
        let c = self.peek().unwrap();
        self.i += 1;
        Ok(match c {
            '.' if self.dot_all => {
                if self.unicode {
                    pair_or_unit(&[])
                } else {
                    Node::Class(vec![(0, 0xFFFF)], false)
                }
            }
            '.' if self.unicode => pair_or_unit(&[(0x0A, 0x0A), (0x0D, 0x0D), (0x2028, 0x2029)]),
            '.' => Node::Any,
            '^' => Node::Start(self.multiline),
            '$' => Node::End(self.multiline),
            '(' => {
                // `(?ims-ims:…)`: the flags as it says inside, then as they
                // were.
                let saved = (self.ignore_case, self.multiline, self.dot_all);
                let modifiers = self.modifiers()?;
                if let Some((add, remove)) = modifiers {
                    let set = |on: &mut bool, k: usize| *on = (*on || add[k]) && !remove[k];
                    set(&mut self.ignore_case, 0);
                    set(&mut self.multiline, 1);
                    set(&mut self.dot_all, 2);
                }
                let (kind, cap) = if modifiers.is_some() {
                    (0, None)
                } else if self.c[self.i..].starts_with(&['?', ':']) {
                    self.i += 2;
                    (0, None)
                } else if self.c[self.i..].starts_with(&['?', '=']) {
                    self.i += 2;
                    (1, None)
                } else if self.c[self.i..].starts_with(&['?', '!']) {
                    self.i += 2;
                    (2, None)
                } else if self.c[self.i..].starts_with(&['?', '<', '=']) {
                    self.i += 3;
                    (3, None)
                } else if self.c[self.i..].starts_with(&['?', '<', '!']) {
                    self.i += 3;
                    (4, None)
                } else if self.c[self.i..].starts_with(&['?', '<']) {
                    // `(?<name>…)`
                    self.i += 2;
                    let name = self.group_name()?;
                    let g = self.groups;
                    self.groups += 1;
                    if self.declared.contains(&name) {
                        return Err(self.error("Duplicate capture group name"));
                    }
                    self.declared.push(name);
                    (0, Some(g))
                } else {
                    let g = self.groups;
                    self.groups += 1;
                    (0, Some(g))
                };
                self.depth += 1;
                if self.depth > MAX_NESTING || crate::stack::low() {
                    return Err(self.error("Regular expression too large"));
                }
                let inner = self.alternation()?;
                (self.ignore_case, self.multiline, self.dot_all) = saved;
                self.depth -= 1;
                if self.peek() != Some(')') {
                    return Err(self.error("Unterminated group"));
                }
                self.i += 1;
                match kind {
                    0 => Node::Group(Box::new(inner), cap),
                    k => Node::Look(Box::new(inner), k == 1 || k == 3, k >= 3),
                }
            }
            ')' => return Err(self.error("Unmatched ')'")),
            '[' if self.sets => self.class_set()?,
            '[' => self.class()?,
            '\\' => self.escape()?,
            '{' if self.braces_at_atom() => return Err(self.error("Nothing to repeat")),
            '{' | '}' | ']' if self.unicode => return Err(self.error("Lone quantifier brackets")),
            '*' | '+' | '?' => return Err(self.error("Nothing to repeat")),
            c if !self.unicode => Node::Char(self.lead_unit(c)),
            c => match self.lone_at(self.i - 1) {
                Some(u) => Node::Char(u),
                None => self.char_here(c),
            },
        })
    }

    /// Whether a `{` just consumed as an atom is a quantifier (an error).
    fn braces_at_atom(&mut self) -> bool {
        self.i -= 1;
        let q = self.braces().is_some();
        if !q {
            self.i += 1;
        }
        q
    }

    /// A group's name, past its `<`, and its `>`.
    fn group_name(&mut self) -> Result<String, String> {
        // (A lone surrogate is no name's: its unit stands for itself.)
        let Some((name, end)) = group_name_at(self.c, self.i)
            .filter(|&(_, end)| !self.lone.iter().any(|&(at, _)| (self.i..end).contains(&at)))
        else {
            return Err(self.error("Invalid capture group name"));
        };
        self.i = end;
        Ok(name)
    }

    fn escape(&mut self) -> Result<Node, String> {
        let Some(e) = self.peek() else {
            return Err(self.error("\\ at end of pattern"));
        };
        self.i += 1;
        Ok(match e {
            // `\k<name>`: a named group's backreference (else, without
            // named groups and `u`, a `k`).
            'k' if !self.names.is_empty() || self.unicode => {
                if self.peek() != Some('<') {
                    return Err(self.error("Invalid named reference"));
                }
                self.i += 1;
                let name = self.group_name()?;
                // (Of a name's groups in different alternatives, the one
                // that matched: the others match empty.)
                let refs: Vec<Node> = self
                    .names
                    .iter()
                    .filter(|(n, _)| *n == name)
                    .map(|&(_, g)| Node::BackRef(g, self.case()))
                    .collect();
                match refs.len() {
                    0 => return Err(self.error("Invalid named capture referenced")),
                    1 => refs.into_iter().next().unwrap(),
                    _ => Node::Seq(refs),
                }
            }
            'b' => Node::Boundary(true, self.case()),
            'B' => Node::Boundary(false, self.case()),
            // (In `v` mode, a property of strings too.)
            'p' | 'P' if self.sets => {
                let (set, _) = self.set_property(e == 'P')?;
                self.set_node(set)
            }
            'p' | 'P' if self.unicode => {
                let set = self.property(e == 'P')?;
                self.cp_class_here(set, false)
            }
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                let (ranges, neg) = self.class_escape(e);
                if neg && self.unicode { pair_or_unit(&ranges) } else { Node::Class(ranges, neg) }
            }
            'u' if self.unicode && self.peek() == Some('{') => {
                // `\u{…}`: a code point.
                let s = self.i + 1;
                let Some(end) = self.c[s..].iter().position(|&c| c == '}') else {
                    return Err(self.error("Invalid Unicode escape"));
                };
                let hex: String = self.c[s..s + end].iter().collect();
                let cp = u32::from_str_radix(&hex, 16)
                    .ok()
                    .filter(|&v| v <= 0x10FFFF && !hex.is_empty() && hex.chars().all(|c| c.is_ascii_hexdigit()));
                let Some(cp) = cp else {
                    return Err(self.error("Invalid Unicode escape"));
                };
                self.i = s + end + 1;
                // (A lone surrogate, `\u{d83d}`: its unit.)
                char::from_u32(cp).map_or(Node::Char(cp as u16), |c| self.char_here(c))
            }
            '1'..='9' => {
                let s = self.i - 1;
                while self.peek().is_some_and(|c| c.is_ascii_digit()) {
                    self.i += 1;
                }
                let n: usize = self.c[s..self.i].iter().collect::<String>().parse().unwrap_or(0);
                if n <= self.total {
                    Node::BackRef(n, self.case())
                } else if self.unicode {
                    return Err(self.error("Invalid escape"));
                } else {
                    // Not a group: an octal escape, or the digits.
                    self.i = s;
                    let mut v = 0u32;
                    while let Some(d) = self.peek().and_then(|c| c.to_digit(8)) {
                        if v * 8 + d > 0o377 {
                            break;
                        }
                        v = v * 8 + d;
                        self.i += 1;
                    }
                    if self.i == s {
                        self.i += 1;
                        char_node(self.c[s])
                    } else {
                        Node::Char(v as u16)
                    }
                }
            }
            _ => {
                self.i -= 1;
                if self.unicode {
                    self.check_unicode_escape()?;
                }
                match self.char_escape() {
                    u @ 0x10000.. => self.char_here(char::from_u32(u).unwrap()),
                    u => Node::Char(u as u16),
                }
            }
        })
    }

    /// In `u` mode, a class's escape at `self.i` (at its `\`) must be
    /// valid (see [`Parser::check_unicode_escape`]).
    fn check_class_escape(&mut self) -> Result<(), String> {
        if !self.unicode || self.peek() != Some('\\') {
            return Ok(());
        }
        match self.c.get(self.i + 1) {
            Some('d' | 'D' | 'w' | 'W' | 's' | 'S' | 'b' | '-' | 'p' | 'P') => Ok(()),
            Some(_) => {
                self.i += 1;
                let r = self.check_unicode_escape();
                self.i -= 1;
                r
            }
            None => Ok(()),
        }
    }

    /// In `u` mode, the escape at `self.i` (past the `\`) must be a
    /// syntax character's, `/`, `-` (in a class) or a valid character
    /// escape.
    fn check_unicode_escape(&self) -> Result<(), String> {
        let e = self.c[self.i];
        let next = |k: usize| self.c.get(self.i + k).copied();
        let hex = |from: usize, n: usize| (0..n).all(|k| next(from + k).is_some_and(|c| c.is_ascii_hexdigit()));
        let ok = match e {
            '^' | '$' | '\\' | '.' | '*' | '+' | '?' | '(' | ')' | '[' | ']' | '{' | '}' | '|' | '/' => true,
            'n' | 'r' | 't' | 'v' | 'f' => true,
            '0' => !next(1).is_some_and(|c| c.is_ascii_digit()),
            'x' => hex(1, 2),
            'u' => {
                hex(1, 4)
                    || next(1) == Some('{') && {
                        let digits = (2..).take_while(|&k| next(k).is_some_and(|c| c.is_ascii_hexdigit())).count();
                        digits > 0 && next(2 + digits) == Some('}')
                    }
            }
            'c' => next(1).is_some_and(|c| c.is_ascii_alphabetic()),
            _ => false,
        };
        if ok { Ok(()) } else { Err(self.error("Invalid escape")) }
    }

    /// The code unit of a character escape at `self.i` (after the `\`), or
    /// in `u` mode the code point of a surrogate pair's, `\ud83d\ude00`.
    fn char_escape(&mut self) -> u32 {
        let e = self.c[self.i];
        self.i += 1;
        let hex = |p: &mut Self, n: usize| {
            let s: String = p.c.get(p.i..p.i + n)?.iter().collect();
            // (Not `from_str_radix` alone: it takes a sign, `\x+1`.)
            if !s.chars().all(|c| c.is_ascii_hexdigit()) {
                return None;
            }
            let v = u16::from_str_radix(&s, 16).ok()?;
            p.i += n;
            Some(v)
        };
        let u = match e {
            'n' => 10,
            'r' => 13,
            't' => 9,
            'v' => 11,
            'f' => 12,
            '0' if !self.peek().is_some_and(|c| c.is_ascii_digit()) => 0,
            // A legacy octal escape (Annex B, not `u` mode): up to 0o377.
            '0'..='7' if !self.unicode => {
                let mut v = e.to_digit(8).unwrap();
                // (Three digits at most, leading zeros too; two from `\4`.)
                let mut n = if v < 4 { 2 } else { 1 };
                while let Some(d) = self.peek().and_then(|c| c.to_digit(8)) {
                    if n == 0 {
                        break;
                    }
                    n -= 1;
                    v = v * 8 + d;
                    self.i += 1;
                }
                v as u16
            }
            'x' => hex(self, 2).unwrap_or(b'x' as u16),
            'u' => hex(self, 4).unwrap_or(b'u' as u16),
            'c' => match self.peek() {
                Some(l) if l.is_ascii_alphabetic() => {
                    self.i += 1;
                    (l as u16) % 32
                }
                // (Annex B: a backslash, the `c` then a character of its own.)
                _ => {
                    self.i -= 1;
                    b'\\' as u16
                }
            },
            c if self.unicode => self.point(c) as u16,
            c => self.lead_unit(c),
        } as u32;
        // (`u` mode: `\uD83D\uDE00`, a surrogate pair's escapes, is the one
        // code point.)
        if self.unicode
            && (0xD800..0xDC00).contains(&u)
            && self.c.get(self.i..self.i + 2) == Some(&['\\', 'u'])
            && let Some(t) = self
                .c
                .get(self.i + 2..self.i + 6)
                .and_then(|h| u32::from_str_radix(&h.iter().collect::<String>(), 16).ok())
            && (0xDC00..0xE000).contains(&t)
        {
            self.i += 6;
            return 0x10000 + ((u - 0xD800) << 10) + (t - 0xDC00);
        }
        u
    }

    /// Outside `u` mode, the unit that character `c`, just consumed, is
    /// first: of an astral one, its lead, its trail left at `self.i` as
    /// the next atom or class member (the pattern is code units).
    fn lead_unit(&mut self, c: char) -> u16 {
        if let Some(u) = self.lone_at(self.i - 1) {
            return u;
        }
        let mut b = [0u16; 2];
        let units = c.encode_utf16(&mut b);
        if let [_, t] = units {
            self.half = Some(*t);
            self.i -= 1;
        }
        units[0]
    }

    fn class(&mut self) -> Result<Node, String> {
        let neg = self.peek() == Some('^');
        if neg {
            self.i += 1;
        }
        // (Code points: units but in `u` mode.)
        let mut ranges: Vec<(u32, u32)> = Vec::new();
        loop {
            let Some(c) = self.peek() else {
                return Err(self.error("Unterminated character class"));
            };
            if c == ']' {
                self.i += 1;
                break;
            }
            self.check_class_escape()?;
            // One end: a code unit, or a class escape (`\d`: no range).
            let lo = match self.class_atom() {
                Ok(u) => u,
                Err(set) => {
                    if self.unicode && self.peek() == Some('-') && self.c.get(self.i + 1).is_some_and(|&c| c != ']') {
                        return Err(self.error("Invalid character class"));
                    }
                    ranges.extend(set);
                    continue;
                }
            };
            if self.peek() == Some('-') && self.c.get(self.i + 1).is_some_and(|&c| c != ']') {
                self.i += 1;
                self.check_class_escape()?;
                match self.class_atom() {
                    Ok(hi) if hi >= lo => ranges.push((lo, hi)),
                    Ok(_) => return Err(self.error("Range out of order in character class")),
                    Err(_) if self.unicode => return Err(self.error("Invalid character class")),
                    Err(set) => {
                        ranges.push((lo, lo));
                        ranges.push((b'-' as u32, b'-' as u32));
                        ranges.extend(set);
                    }
                }
            } else {
                ranges.push((lo, lo));
            }
        }
        if let Some(m) = self.pending.take() {
            return Err(m);
        }
        if self.unicode {
            return Ok(self.cp_class_here(ranges, neg));
        }
        let mut units: Vec<(u16, u16)> = ranges.into_iter().map(|(lo, hi)| (lo as u16, hi as u16)).collect();
        units.sort();
        Ok(Node::Class(units, neg))
    }

    /// A class member: a code point (a code unit but in `u` mode), or
    /// (`Err`) a class escape's ranges.
    fn class_atom(&mut self) -> Result<u32, Vec<(u32, u32)>> {
        if let Some(t) = self.half.take() {
            self.i += 1;
            return Ok(t as u32);
        }
        let c = self.c[self.i];
        self.i += 1;
        if c != '\\' {
            if self.unicode {
                return Ok(self.point(c));
            }
            return Ok(self.lead_unit(c) as u32);
        }
        let Some(e) = self.peek() else { return Ok(b'\\' as u32) };
        let wide = |r: Vec<(u16, u16)>| r.into_iter().map(|(lo, hi)| (lo as u32, hi as u32)).collect::<Vec<_>>();
        match e {
            'd' | 'D' | 'w' | 'W' | 's' | 'S' => {
                self.i += 1;
                let (r, neg) = self.class_escape(e);
                Err(match (neg, self.unicode) {
                    (false, _) => wide(r),
                    (true, false) => wide(complement(&r)),
                    (true, true) => complement_points(&wide(r)),
                })
            }
            'p' | 'P' if self.unicode => {
                self.i += 1;
                // (An invalid name: no ranges, the error noted for later.)
                match self.property(e == 'P') {
                    Ok(set) => Err(set),
                    Err(m) => {
                        self.pending.get_or_insert(m);
                        Err(Vec::new())
                    }
                }
            }
            'b' => {
                self.i += 1;
                Ok(8)
            }
            '-' => {
                self.i += 1;
                Ok(b'-' as u32)
            }
            // `\c` and a digit or `_`, in a class (Annex B): a control code.
            'c' if !self.unicode && self.c.get(self.i + 1).is_some_and(|&d| d.is_ascii_digit() || d == '_') => {
                let d = self.c[self.i + 1];
                self.i += 2;
                Ok(d as u32 % 32)
            }
            'u' if self.unicode && self.c.get(self.i + 1) == Some(&'{') => {
                let s = self.i + 2;
                let end = self.c[s..].iter().position(|&c| c == '}').unwrap_or(0);
                let hex: String = self.c[s..s + end].iter().collect();
                self.i = s + end + 1;
                Ok(u32::from_str_radix(&hex, 16).map_or(0, |v| v.min(0x10FFFF)))
            }
            _ => Ok(self.char_escape()),
        }
    }

    /// `\p{…}` (or `\P{…}`, `neg`) at `self.i` (past the `p`), in `u` mode:
    /// the code points of the property (a binary one, a general category,
    /// a script, … by any of their names: see `unicode_props`).
    fn property(&mut self, neg: bool) -> Result<Vec<(u32, u32)>, String> {
        if self.peek() != Some('{') {
            return Err(self.error("Invalid property name"));
        }
        let s = self.i + 1;
        let Some(end) = self.c[s..].iter().position(|&c| c == '}') else {
            return Err(self.error("Invalid property name"));
        };
        let name: String = self.c[s..s + end].iter().collect();
        self.i = s + end + 1;
        let names = &crate::unicode_props::NAMES;
        let Ok(k) = names.binary_search_by(|(n, _)| (*n).cmp(name.as_str())) else {
            return Err(self.error("Invalid property name"));
        };
        let set = crate::unicode_props::SETS[names[k].1 as usize];
        Ok(if neg { complement_points(set) } else { set.to_vec() })
    }
}

/// A `v` mode class's members: code points (sorted, merged inclusive
/// ranges) and strings of any other length than one.
#[derive(Default)]
struct ClassSet {
    cps: Vec<(u32, u32)>,
    strs: std::collections::BTreeSet<Vec<u32>>,
}

impl ClassSet {
    fn of_ranges(r: Vec<(u32, u32)>) -> ClassSet {
        ClassSet { cps: merge(r), strs: Default::default() }
    }

    /// A string's set: a code point's if it is one.
    fn of_string(s: Vec<u32>) -> ClassSet {
        if s.len() == 1 {
            return ClassSet::of_ranges(vec![(s[0], s[0])]);
        }
        ClassSet { cps: Vec::new(), strs: [s].into_iter().collect() }
    }

    fn union(mut self, o: ClassSet) -> ClassSet {
        self.cps.extend(o.cps);
        self.cps = merge(std::mem::take(&mut self.cps));
        self.strs.extend(o.strs);
        self
    }

    fn intersect(self, o: ClassSet) -> ClassSet {
        let cps = intersect_points(&self.cps, &o.cps);
        ClassSet { cps, strs: self.strs.intersection(&o.strs).cloned().collect() }
    }

    fn subtract(self, o: ClassSet) -> ClassSet {
        let cps = intersect_points(&self.cps, &complement_points(&o.cps));
        ClassSet { cps, strs: self.strs.difference(&o.strs).cloned().collect() }
    }

    /// The set with each member simply case folded (MaybeSimpleCaseFolding,
    /// `i` and `v`).
    fn folded(self) -> ClassSet {
        let mut cps = Vec::new();
        for (lo, hi) in self.cps {
            for c in lo..=hi {
                let f = fold_point(c);
                cps.push((f, f));
            }
        }
        let strs = self.strs.into_iter().map(|s| s.into_iter().map(fold_point).collect()).collect();
        ClassSet { cps: merge(cps), strs }
    }
}

/// Sorted inclusive ranges `r`, overlapping and adjacent ones merged.
fn merge(mut r: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    r.sort_unstable();
    let mut out: Vec<(u32, u32)> = Vec::with_capacity(r.len());
    for (lo, hi) in r {
        match out.last_mut() {
            Some((_, h)) if lo <= h.saturating_add(1) => *h = (*h).max(hi),
            _ => out.push((lo, hi)),
        }
    }
    out
}

/// The code points in both sorted, merged ranges `a` and `b`.
fn intersect_points(a: &[(u32, u32)], b: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let (mut i, mut j, mut out) = (0, 0, Vec::new());
    while i < a.len() && j < b.len() {
        let (lo, hi) = (a[i].0.max(b[j].0), a[i].1.min(b[j].1));
        if lo <= hi {
            out.push((lo, hi));
        }
        if a[i].1 < b[j].1 { i += 1 } else { j += 1 }
    }
    out
}

/// Code point `c`'s simple case folding (scf: CaseFolding.txt's C and S
/// mappings, `unicode_casefold::SIMPLE`, of the Unicode version of the
/// `char` tables `toUpperCase` uses), or `c`.
fn fold_point(c: u32) -> u32 {
    let t = &crate::unicode_casefold::SIMPLE;
    match t.binary_search_by_key(&c, |&(from, _)| from) {
        Ok(k) => t[k].1,
        Err(_) => c,
    }
}

/// The code points that fold together with an astral one (scf), each
/// such set sorted: the matcher compares an astral character, a surrogate
/// pair, exactly, so `u` mode's `i` adds them to a set it is in (see
/// [`fold_closure`]). (One has a BMP member: U+1DF95 folds to `ß`.)
fn astral_folds() -> &'static [Vec<u32>] {
    use std::sync::OnceLock;
    static SETS: OnceLock<Vec<Vec<u32>>> = OnceLock::new();
    SETS.get_or_init(|| {
        let mut by: std::collections::BTreeMap<u32, Vec<u32>> = std::collections::BTreeMap::new();
        for &(from, to) in crate::unicode_casefold::SIMPLE.iter() {
            by.entry(to).or_insert_with(|| vec![to]).push(from);
        }
        by.into_values()
            .filter(|m| m.iter().any(|&c| c > 0xFFFF))
            .map(|mut m| {
                m.sort_unstable();
                m
            })
            .collect()
    })
}

/// Code points `ranges` with every code point that folds together with an
/// astral one of them, or with an astral one folding together with one of
/// them (CharacterSetMatcher with `i` and `u` or `v`: a set matches a
/// character if one of its members folds as it does). The BMP's others
/// the matcher finds by folding units.
fn fold_closure(ranges: Vec<(u32, u32)>) -> Vec<(u32, u32)> {
    let mut r = merge(ranges);
    let mut more = Vec::new();
    // (Without astral members, only the sets with a BMP one can be in: a
    // class made of BMP ranges alone costs a check of those.)
    let astral = r.last().is_some_and(|&(_, hi)| hi > 0xFFFF);
    for m in astral_folds().iter().filter(|m| astral || m[0] <= 0xFFFF) {
        if m.iter().any(|&c| in_points(&r, c)) {
            more.extend(m.iter().map(|&c| (c, c)));
        }
    }
    if !more.is_empty() {
        r.extend(more);
        r = merge(r);
    }
    r
}

/// The code points simple case folding changes (made once): with `i` and
/// `v`, a complement has only the others (CharacterComplement).
// (The table's keys: folding each code point to find them took 7 ms.)
fn unfolded_points() -> &'static [(u32, u32)] {
    static SET: std::sync::OnceLock<Vec<(u32, u32)>> = std::sync::OnceLock::new();
    SET.get_or_init(|| merge(crate::unicode_casefold::SIMPLE.iter().map(|&(c, _)| (c, c)).collect()))
}

/// Each property of strings' set (`unicode_strings`; `RGI_Emoji` their
/// union), by name, made once.
fn string_property(name: &str) -> Option<&'static ClassSet> {
    static SETS: std::sync::OnceLock<Vec<(&'static str, ClassSet)>> = std::sync::OnceLock::new();
    let sets = SETS.get_or_init(|| {
        let mut all = ClassSet::default();
        let mut out = Vec::new();
        for (n, text) in crate::unicode_strings::STRINGS.iter() {
            let mut set = ClassSet::default();
            for line in text.split('\n') {
                set = set.union(ClassSet::of_string(line.chars().map(|c| c as u32).collect()));
            }
            all = all.union(ClassSet { cps: set.cps.clone(), strs: set.strs.clone() });
            out.push((*n, set));
        }
        out.push(("RGI_Emoji", all));
        out
    });
    sets.iter().find(|(n, _)| *n == name).map(|(_, s)| s)
}

/// An operand of a `v` mode class: a single character (which may begin a
/// range), or a set, with whether it may contain strings (as the grammar
/// says, MayContainStrings).
enum Operand {
    Char(u32),
    Set(ClassSet, bool),
}

/// The code points `0..=0x10FFFF` not in sorted ranges `r`.
fn complement_points(r: &[(u32, u32)]) -> Vec<(u32, u32)> {
    let mut r = r.to_vec();
    r.sort();
    let mut out = Vec::new();
    let mut next = 0;
    for &(lo, hi) in &r {
        if lo > next {
            out.push((next, lo - 1));
        }
        next = next.max(hi + 1);
    }
    if next <= 0x10FFFF {
        out.push((next, 0x10FFFF));
    }
    out
}

/// A class of code points `ranges` (negated if `neg`), in `u` mode: of a
/// unit for the BMP's, and of a surrogate pair for the astral ones' (tried
/// first: an astral character is one, not its halves).
fn cp_class(mut ranges: Vec<(u32, u32)>, neg: bool) -> Node {
    ranges.sort();
    let mut astral: Vec<(u32, u32)> =
        ranges.iter().filter(|r| r.1 >= 0x10000).map(|&(lo, hi)| (lo.max(0x10000), hi.min(0x10FFFF))).collect();
    let bmp: Vec<(u16, u16)> =
        ranges.iter().filter(|r| r.0 <= 0xFFFF).map(|&(lo, hi)| (lo as u16, hi.min(0xFFFF) as u16)).collect();
    if neg {
        astral = complement_points(&astral)
            .into_iter()
            .filter(|r| r.1 >= 0x10000)
            .map(|(lo, hi)| (lo.max(0x10000), hi))
            .collect();
    }
    let mut alts = Vec::new();
    if !astral.is_empty() {
        alts.push(Node::Astral(astral));
    }
    alts.push(if neg { Node::Alone(bmp, true) } else { Node::Class(bmp, false) });
    if alts.len() == 1 {
        return alts.pop().unwrap();
    }
    Node::Alt(alts)
}

/// In `u` mode, a character but those in `excluded` (`.`, `\W`) matches
/// as one code point: a surrogate pair whole, or a unit that is no pair's
/// half (which backtracking, or a lookbehind matching backwards, would
/// otherwise split a pair at).
fn pair_or_unit(excluded: &[(u16, u16)]) -> Node {
    Node::Alt(vec![surrogate_pair(), Node::Alone(excluded.to_vec(), true)])
}

/// A surrogate pair: an astral character in `u` mode.
fn surrogate_pair() -> Node {
    Node::Seq(vec![Node::Class(vec![(0xD800, 0xDBFF)], false), Node::Class(vec![(0xDC00, 0xDFFF)], false)])
}

fn char_node(c: char) -> Node {
    let mut b = [0u16; 2];
    match c.encode_utf16(&mut b) {
        [u] => Node::Char(*u),
        [a, b] => Node::Seq(vec![Node::Char(*a), Node::Char(*b)]),
        _ => unreachable!(),
    }
}

/// `\d`, `\w`, `\s` and their negations: the ranges, and whether negated.
fn class_escape(e: char) -> (Vec<(u16, u16)>, bool) {
    let r = match e.to_ascii_lowercase() {
        'd' => vec![(0x30, 0x39)],
        'w' => vec![(0x30, 0x39), (0x41, 0x5A), (0x5F, 0x5F), (0x61, 0x7A)],
        _ => vec![
            (0x09, 0x0D),
            (0x20, 0x20),
            (0xA0, 0xA0),
            (0x1680, 0x1680),
            (0x2000, 0x200A),
            (0x2028, 0x2029),
            (0x202F, 0x202F),
            (0x205F, 0x205F),
            (0x3000, 0x3000),
            (0xFEFF, 0xFEFF),
        ],
    };
    (r, e.is_ascii_uppercase())
}

fn complement(r: &[(u16, u16)]) -> Vec<(u16, u16)> {
    let mut r = r.to_vec();
    r.sort();
    let mut out = Vec::new();
    let mut next = 0u32;
    for &(lo, hi) in &r {
        if (lo as u32) > next {
            out.push((next as u16, lo - 1));
        }
        next = next.max(hi as u32 + 1);
    }
    if next <= 0xFFFF {
        out.push((next as u16, 0xFFFF));
    }
    out
}

/// The astral code point of the surrogate pair at `s[i..]`, if one is.
fn astral_at(s: &[u16], i: usize) -> Option<u32> {
    let (&a, &b) = (s.get(i)?, s.get(i + 1)?);
    ((0xD800..0xDC00).contains(&a) && (0xDC00..0xE000).contains(&b))
        .then(|| 0x10000 + (((a - 0xD800) as u32) << 10) + (b - 0xDC00) as u32)
}

/// Whether `c` is in sorted inclusive ranges `r`.
fn in_points(r: &[(u32, u32)], c: u32) -> bool {
    let k = r.partition_point(|&(_, hi)| hi < c);
    k < r.len() && r[k].0 <= c
}

/// Whether `s[i]` is no surrogate pair's half (see `Node::Alone`).
#[inline]
fn alone(s: &[u16], i: usize) -> bool {
    match s[i] {
        0xD800..=0xDBFF => !s.get(i + 1).is_some_and(|c| (0xDC00..0xE000).contains(c)),
        0xDC00..=0xDFFF => i == 0 || !(0xD800..0xDC00).contains(&s[i - 1]),
        _ => true,
    }
}

fn is_line_terminator(c: u16) -> bool {
    matches!(c, 0x0A | 0x0D | 0x2028 | 0x2029)
}

fn is_word(c: u16) -> bool {
    matches!(c, 0x30..=0x39 | 0x41..=0x5A | 0x5F | 0x61..=0x7A)
}

/// `c`'s canonical form for case-insensitive matching (its upper case,
/// when that is one code unit).
fn canonical(c: u16) -> u16 {
    if c < 0x80 {
        return (c as u8).to_ascii_uppercase() as u16;
    }
    match char::from_u32(c as u32) {
        Some(ch) => {
            let mut up = ch.to_uppercase();
            match (up.next(), up.next()) {
                (Some(u), None) if (u as u32) < 0x10000 && !(c >= 0x80 && (u as u32) < 0x80) => u as u16,
                _ => c,
            }
        }
        None => c,
    }
}

/// An instruction of a compiled pattern. Jump targets are indices into
/// `Program::code`; a failing instruction backtracks.
#[derive(Clone, Copy, Debug)]
enum Insn {
    /// One code unit.
    Char(u16),
    /// The code units `Program::strs[k]`, in a row.
    Str(u32),
    /// One code unit, case folded: as given, or with its canonical form.
    CharFold {
        c: u16,
        canon: u16,
    },
    /// `.`: anything but a line terminator.
    Any,
    /// A class: ASCII members by `ascii`'s bits, the rest by
    /// `Program::classes[k]`.
    Class {
        ascii: u128,
        k: u32,
    },
    /// A class's unit that is no surrogate pair's half (`Node::Alone`), as
    /// `Class`.
    Alone {
        ascii: u128,
        k: u32,
    },
    /// A surrogate pair of a code point in `Program::astral[k]`.
    Astral(u32),
    /// `^`, `$`: multiline or not.
    Start(bool),
    End(bool),
    /// `\b` (true) or `\B`, as the case says.
    Boundary(bool, Case),
    BackRef(u32, Case),
    /// Continue with the next instruction; on backtracking, at `to`.
    Split(u32),
    Jmp(u32),
    /// Register `r` takes the position.
    Mark(u32),
    /// Group `g` matched from register `r`'s position to here.
    Save {
        g: u32,
        r: u32,
    },
    /// Groups `lo..hi` are cleared (each iteration of a repetition).
    Clear {
        lo: u32,
        hi: u32,
    },
    /// Register `r` takes 0.
    Zero(u32),
    /// A repetition's head, with its count in register `c`: on into the
    /// body (the next instruction) or out to `exit`, greedy or lazy.
    Head {
        c: u32,
        min: u32,
        max: u32,
        greedy: bool,
        exit: u32,
    },
    /// A repetition's body done, having started at register `p`'s
    /// position: an empty iteration past the minimum fails; otherwise the
    /// count goes up, back to `head`.
    Tail {
        c: u32,
        p: u32,
        min: u32,
        head: u32,
    },
    /// A greedy repetition of the single-unit instruction that follows:
    /// as many as match (at most `max`), then fewer on backtracking (at
    /// least `min`); on after that instruction.
    Run {
        min: u32,
        max: u32,
    },
    /// A lazy repetition of the single-unit instruction that follows: as
    /// few as `min`, then one more on each backtracking (at most `max`).
    LazyRun {
        min: u32,
        max: u32,
    },
    /// A lookahead, whose body follows and ends in `LookEnd`; on at
    /// `after`.
    Look {
        negative: bool,
        after: u32,
    },
    LookEnd,
    /// A lookahead (or a lookbehind, `behind`) of the single-unit
    /// instruction that follows: the unit here (before here) matches it,
    /// or doesn't (`negative`); on after that instruction, where it was.
    Peek {
        negative: bool,
        behind: bool,
    },
    /// A lookbehind: its body (ending in `BehindEnd`) matched backwards
    /// from here, right to left (see `Program::backward`); on at `after`.
    Behind {
        negative: bool,
        after: u32,
    },
    BehindEnd,
    /// A step back, one unit (before and after a unit matched backwards).
    Back,
    /// Group `g` matched backwards, from here to register `r`'s position.
    SaveBack {
        g: u32,
        r: u32,
    },
    /// A backreference matched backwards: the text before here.
    BackRefBack(u32, Case),
    Match,
}

/// A compiled pattern.
#[derive(Default)]
struct Program {
    code: Vec<Insn>,
    /// Classes' ranges and negation, for units past ASCII.
    /// (Ranges, negated, and whether for `Insn::Alone`.)
    classes: Vec<(Vec<(u16, u16)>, bool, bool)>,
    /// For each class, folding case: the forms (`Case::canon`) of the units
    /// of its ranges, sorted, so that a unit's is looked up rather than each
    /// range's units folded at every test; `None` for a long class (see
    /// [`class_folds`]). (Made at
    /// the first test of a unit past ASCII: most classes never see one.)
    folds: Vec<std::cell::OnceCell<Option<Vec<u16>>>>,
    /// `Str`'s code units.
    strs: Vec<Vec<u16>>,
    /// `Astral`'s ranges.
    astral: Vec<Vec<(u32, u32)>>,
    /// Registers: positions and repetition counts.
    nregs: usize,
    /// How case compares (`i`, `u`).
    ic: Case,
    /// Compiling a lookbehind's body: matched right to left.
    backward: bool,
}

/// What backtracking pops.
enum Bt {
    /// A choice point: resume at `pc` from `pos`.
    Resume { pc: u32, pos: usize },
    /// A register's earlier value.
    Reg { r: u32, old: usize },
    /// A group's earlier span.
    Cap { g: u32, old: Option<(usize, usize)> },
    /// A greedy run from `base` that matched `n` units: fewer next (at
    /// least `min`), continuing at `pc`.
    Run { pc: u32, min: u32, base: usize, n: usize },
    /// A lazy run that matched `n` units, up to `pos`: one more next (at
    /// most `max`), if the unit (before `pc`) matches there.
    LazyRun { pc: u32, max: u32, pos: usize, n: usize },
    /// A lookahead's body runs: if it fails, continue at `after` from
    /// `pos` when `negative`; `caps` are the captures before it.
    Look(Box<(usize, u32, bool, Captures)>),
    /// The captures before a positive lookahead that matched.
    Caps(Box<Captures>),
}

/// The interpreter's state, kept over an `exec`'s attempts.
#[derive(Default)]
struct Run {
    caps: Captures,
    regs: Vec<usize>,
    stack: Vec<Bt>,
    /// Native code's registers and backtracking stack (see [`Native`]).
    slots: Vec<usize>,
    bt: Vec<usize>,
    /// A stack grew past [`RUN_KEPT`] in this `exec` (see [`Run::trim`]).
    grew: bool,
}

/// Bytes of a [`Run`]'s backtracking stacks kept from one `exec` to the
/// next: past them, they shrink back once it ends.
const RUN_KEPT: usize = 128 << 10;

impl Run {
    /// Its stacks back to their first sizes if an `exec` grew them past
    /// [`RUN_KEPT`]: every regexp keeps its own, for good (compiled ones
    /// aren't freed), and native code's doubles up to 8 MiB
    /// (`NATIVE_STACK_MAX`) when it backtracks deep: CyberChef's patterns
    /// held 360 MiB of them.
    #[inline(always)]
    fn trim(&mut self) {
        if self.grew {
            self.shrink();
        }
    }

    #[cold]
    #[inline(never)]
    fn shrink(&mut self) {
        self.grew = false;
        if self.bt.capacity() * size_of::<usize>() > RUN_KEPT {
            self.bt.truncate(NATIVE_STACK);
            self.bt.shrink_to_fit();
        }
        if self.stack.capacity() * size_of::<Bt>() > RUN_KEPT {
            self.stack = Vec::new();
        }
    }
}

/// `rx::Ctx::wide`: whether unit `c`, past ASCII, is in class `k` of the
/// program, case folded, as the interpreter tests it.
///
/// (`rx::LEAVE` if it panicked, as the two below: the code has no unwind
/// tables, see `jit::unwinding`. Its pieces leave the attempt on it, as
/// on a bail, nothing more matched, and `Native::run` resumes the panic
/// as the code returns, before it reads the result.)
unsafe extern "C" fn rx_wide_rt(ctx: *const crate::jit::rx::Ctx, k: usize, c: u64) -> u64 {
    crate::jit::unwinding(crate::jit::rx::LEAVE, || {
        crate::jit::failpoint!(RxWide);
        let p = unsafe { &*((*ctx).prog as *const Program) };
        p.class_matches(k as u32, c as u16) as u64
    })
}

/// `rx::Ctx::fold`: whether unit `c`, past ASCII, folds as character `x`.
unsafe extern "C" fn rx_fold_rt(ctx: *const crate::jit::rx::Ctx, x: u64, c: u64) -> u64 {
    crate::jit::unwinding(crate::jit::rx::LEAVE, || {
        crate::jit::failpoint!(RxFold);
        let p = unsafe { &*((*ctx).prog as *const Program) };
        (p.ic.canon(c as u16) == p.ic.canon(x as u16)) as u64
    })
}

/// For the native `rx_fold` of character `c` of canonical form `canon`:
/// the upper case of the ASCII units folding as `c` (an ASCII unit `a`
/// matches if its upper case is it; without `u` that is `canon`; with,
/// `ſ` and the Kelvin sign fold to ASCII too), or none (0xFFFF).
fn ascii_upper(ic: Case, canon: u16) -> u32 {
    match ic {
        Case::Unicode if canon < 128 => (canon as u8).to_ascii_uppercase() as u32,
        Case::Unicode => 0xFFFF,
        _ => canon as u32,
    }
}

/// `rx::Ctx::astral`: whether astral code point `c` is in the program's
/// astral ranges `k`.
unsafe extern "C" fn rx_astral_rt(ctx: *const crate::jit::rx::Ctx, k: usize, c: u64) -> u64 {
    crate::jit::unwinding(crate::jit::rx::LEAVE, || {
        crate::jit::failpoint!(RxAstral);
        let p = unsafe { &*((*ctx).prog as *const Program) };
        in_points(&p.astral[k], c as u32) as u64
    })
}

/// The exec at which a pattern is compiled to native code: `CLOISON_NO_JIT`
/// or `CLOISON_NO_RX_JIT` set, never.
fn native_after() -> u32 {
    static AFTER: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *AFTER.get_or_init(|| {
        if std::env::var_os("CLOISON_NO_JIT").is_some() || std::env::var_os("CLOISON_NO_RX_JIT").is_some() {
            u32::MAX
        } else {
            NATIVE_AFTER
        }
    })
}

/// Execs of a pattern before it's compiled to native code.
const NATIVE_AFTER: u32 = 3;

/// The native backtracking stack's first size and largest, in words: a
/// match that needs more is the interpreter's.
const NATIVE_STACK: usize = 1 << 10;
const NATIVE_STACK_MAX: usize = 1 << 20;

/// A program as native code (`jit::rx`): one piece per instruction (a run
/// and its unit share one), then `rx_fail`, `rx_nomatch` and the runs'
/// backtracking pieces. Its registers (`Run::slots`): a scratch one (for
/// the entries below a run's), the program's, then two per group.
struct Native {
    code: crate::jit::rx::Code,
    /// The records pieces point at.
    _runs: Box<[crate::jit::rx::Run]>,
    _heads: Box<[crate::jit::rx::Head]>,
    /// The classes `ctx` points at.
    _classes: Box<[crate::jit::rx::Class]>,
    _ranges: Vec<Vec<[u16; 2]>>,
    /// `rx_nomatch`'s address.
    nomatch: usize,
    /// The first group's register, and the number of registers.
    caps_at: usize,
    slots: usize,
    /// The context its code runs with: made once, an attempt setting its
    /// stack's limit and the program (see [`Native::run`]).
    ctx: std::cell::UnsafeCell<crate::jit::rx::Ctx>,
}

impl Native {
    /// `re`'s program compiled, if it has only instructions that compile
    /// (not backreferences or lookaheads).
    #[cold]
    fn compile(re: &Regex) -> Option<Native> {
        use crate::jit::rx::{self, Imm64, Piece, To};
        let code = &re.prog.code;
        // (Nor `\b` where `i` and `u` widen the word characters.)
        if code.iter().any(|i| matches!(i, Insn::Boundary(_, Case::Unicode))) {
            return None;
        }
        // Each instruction's piece (a run's unit: the run's).
        let mut idx = vec![0; code.len() + 1];
        let (mut n, mut nruns, mut nheads) = (0, 0, 0);
        let mut i = 0;
        while i < code.len() {
            idx[i] = n;
            n += 1;
            match code[i] {
                Insn::BackRef(..)
                | Insn::Look { .. }
                | Insn::LookEnd
                | Insn::Peek { .. }
                | Insn::Behind { .. }
                | Insn::BehindEnd
                | Insn::Back
                | Insn::SaveBack { .. }
                | Insn::BackRefBack(..) => return None,
                Insn::Run { .. } | Insn::LazyRun { .. } => {
                    idx[i + 1] = idx[i];
                    nruns += 1;
                    i += 2;
                    continue;
                }
                Insn::Head { .. } => nheads += 1,
                _ => {}
            }
            i += 1;
        }
        let caps_at = 1 + re.prog.nregs;
        let slots = caps_at + 2 * re.groups;
        if slots > 0xFFFF {
            return None;
        }
        let (fail, nomatch) = (n, n + 1);
        let mut runs: Box<[rx::Run]> = (0..nruns).map(|_| rx::Run::default()).collect();
        let mut heads: Box<[rx::Head]> = (0..nheads).map(|_| rx::Head::default()).collect();
        let ranges: Vec<Vec<[u16; 2]>> =
            re.prog.classes.iter().map(|(r, ..)| r.iter().map(|&(lo, hi)| [lo, hi]).collect()).collect();
        let classes: Box<[rx::Class]> = re
            .prog
            .classes
            .iter()
            .zip(&ranges)
            .map(|((_, neg, alone), r)| rx::Class {
                ranges: r.as_ptr(),
                n: r.len(),
                neg: *neg as usize | (*alone as usize) << 1,
            })
            .collect();
        let reg = |r: u32| 1 + r as usize;
        let group = |g: u32| caps_at + 2 * g as usize;
        let piece = |name| Piece::new(name, To::Piece(fail));
        // (`u` or `v` with `i`: the pieces testing a unit past ASCII by the
        // runtime, rather than bailing; the others make no call.)
        let u = re.fold == Case::Unicode;
        let mut pieces = Vec::with_capacity(n + 2 + nruns);
        let mut backs = Vec::with_capacity(nruns);
        // (head, its exit's piece, its body's piece)
        let mut head_at = Vec::with_capacity(nheads);
        let (mut runs_k, mut heads_k) = (0, 0);
        let mut i = 0;
        while i < code.len() {
            let p = match code[i] {
                Insn::Char(c) => Piece { imm: c as u32, ..piece("rx_char") },
                Insn::CharFold { c, canon } => Piece {
                    imm: c as u32 | ascii_upper(re.fold, canon) << 16,
                    ..piece(if u { "rx_fold_u" } else { "rx_fold" })
                },
                Insn::Any => piece("rx_any"),
                Insn::Class { ascii, k } => Piece {
                    imm: k,
                    imm64: Imm64::Value(ascii as u64),
                    imm64b: (ascii >> 64) as u64,
                    ..piece(if u { "rx_class_u" } else { "rx_class" })
                },
                // (A surrogate pair's half fails: see `rx_alone`.)
                Insn::Alone { ascii, k } => Piece {
                    imm: k,
                    imm64: Imm64::Value(ascii as u64),
                    imm64b: (ascii >> 64) as u64,
                    ..piece("rx_alone")
                },
                Insn::Str(k) => {
                    let u = &re.prog.strs[k as usize];
                    Piece { imm: u.len() as u32, imm64: Imm64::Value(u.as_ptr() as u64), ..piece("rx_str") }
                }
                Insn::Start(m) => piece(if m { "rx_start_m" } else { "rx_start" }),
                Insn::End(m) => piece(if m { "rx_end_m" } else { "rx_end" }),
                Insn::Boundary(b, _) => Piece { imm: b as u32, ..piece("rx_boundary") },
                Insn::Split(to) => Piece { imm64: Imm64::Piece(idx[to as usize]), ..piece("rx_split") },
                Insn::Jmp(to) => Piece { cont: To::Piece(idx[to as usize]), ..piece("rx_jmp") },
                Insn::Mark(r) => Piece { imm: reg(r) as u32, ..piece("rx_mark") },
                Insn::Zero(r) => Piece { imm: reg(r) as u32, ..piece("rx_zero") },
                Insn::Save { g, r } => Piece { imm: (group(g) | reg(r) << 16) as u32, ..piece("rx_save") },
                Insn::Clear { lo, hi } => Piece { imm: (group(lo) | group(hi) << 16) as u32, ..piece("rx_clear") },
                Insn::Head { c, min, max, greedy, exit } => {
                    let h = &mut heads[heads_k];
                    (h.c, h.min, h.max) = (reg(c), min as usize, max as usize);
                    head_at.push((heads_k, idx[exit as usize], idx[i + 1]));
                    heads_k += 1;
                    Piece {
                        imm64: Imm64::Value(h as *const rx::Head as u64),
                        ..piece(if greedy { "rx_head" } else { "rx_lazy_head" })
                    }
                }
                Insn::Tail { c, p, min, head } => Piece {
                    imm: (reg(c) | reg(p) << 16) as u32,
                    imm64: Imm64::Value(min as u64),
                    cont: To::Piece(idx[head as usize]),
                    ..piece("rx_tail")
                },
                Insn::Run { min, max } | Insn::LazyRun { min, max } => {
                    let greedy = matches!(code[i], Insn::Run { .. });
                    let r = &mut runs[runs_k];
                    runs_k += 1;
                    (r.min, r.max) = (min as usize, max as usize);
                    let names = match code[i + 1] {
                        Insn::Char(c) => {
                            r.k = c as usize;
                            ["rx_run_char", "rx_lazy_char", "rx_lazyback_char"]
                        }
                        Insn::CharFold { c, canon } => {
                            r.k = c as usize | (ascii_upper(re.fold, canon) as usize) << 16;
                            if u {
                                ["rx_run_fold_u", "rx_lazy_fold_u", "rx_lazyback_fold_u"]
                            } else {
                                ["rx_run_fold", "rx_lazy_fold", "rx_lazyback_fold"]
                            }
                        }
                        Insn::Any => ["rx_run_any", "rx_lazy_any", "rx_lazyback_any"],
                        Insn::Class { ascii, k } => {
                            (r.lo, r.hi, r.k) = (ascii as u64, (ascii >> 64) as u64, k as usize);
                            if u {
                                ["rx_run_class_u", "rx_lazy_class_u", "rx_lazyback_class_u"]
                            } else {
                                ["rx_run_class", "rx_lazy_class", "rx_lazyback_class"]
                            }
                        }
                        i => unreachable!("a run of {i:?}"),
                    };
                    let rec = Imm64::Value(r as *const rx::Run as u64);
                    let back = if greedy { "rx_back" } else { names[2] };
                    backs.push(Piece { imm64: rec, cont: To::Piece(idx[i + 2]), ..piece(back) });
                    pieces.push(Piece { imm64: rec, ..piece(if greedy { names[0] } else { names[1] }) });
                    i += 2;
                    continue;
                }
                Insn::Astral(k) => Piece { imm: k, ..piece("rx_astral") },
                Insn::Match => piece("rx_match"),
                Insn::BackRef(..)
                | Insn::Look { .. }
                | Insn::LookEnd
                | Insn::Peek { .. }
                | Insn::Behind { .. }
                | Insn::BehindEnd
                | Insn::Back
                | Insn::SaveBack { .. }
                | Insn::BackRefBack(..) => unreachable!(),
            };
            pieces.push(p);
            i += 1;
        }
        debug_assert_eq!(pieces.len(), n);
        pieces.push(piece("rx_fail"));
        pieces.push(piece("rx_nomatch"));
        pieces.extend(backs);
        let native = rx::Code::assemble(&pieces)?;
        for (k, r) in runs.iter_mut().enumerate() {
            r.back = native.at[nomatch + 1 + k];
        }
        for (k, exit, body) in head_at {
            (heads[k].exit, heads[k].body) = (native.at[exit], native.at[body]);
        }
        let ctx = std::cell::UnsafeCell::new(rx::Ctx {
            limit: std::ptr::null_mut(),
            classes: classes.as_ptr(),
            ic: match re.fold {
                Case::Exact => 0,
                Case::Fold => 1,
                Case::Unicode => 2,
            },
            prog: std::ptr::null(),
            wide: rx_wide_rt,
            fold: rx_fold_rt,
            astral: rx_astral_rt,
        });
        Some(Native {
            ctx,
            nomatch: native.at[nomatch],
            code: native,
            _runs: runs,
            _heads: heads,
            _classes: classes,
            _ranges: ranges,
            caps_at,
            slots,
        })
    }

    /// `run`'s registers and stack set up for attempts: every group unset,
    /// and at the stack's bottom, the entry that ends a failed attempt.
    fn begin(&self, run: &mut Run) {
        let Run { slots, bt, .. } = run;
        if slots.len() != self.slots {
            slots.resize(self.slots, 0);
        }
        slots[self.caps_at..].fill(crate::jit::rx::NONE);
        if bt.len() < NATIVE_STACK {
            bt.resize(NATIVE_STACK, 0);
        }
        bt[0] = self.nomatch;
    }

    /// An attempt at `at` (after [`Native::begin`], and attempts that
    /// failed), as [`Program::run`]: whether it matched, or `None` if it's
    /// the interpreter's (the stack filled, or a unit past ASCII needs
    /// folding). That leaves registers changed.
    fn run(&self, re: &Regex, s: &[u16], at: usize, run: &mut Run) -> Option<bool> {
        use crate::jit::rx;
        let Run { caps, slots, bt, grew, .. } = run;
        // (The context made with the code, its fields that change set: an
        // attempt is made at each start, and making all seven cost
        // Octane's RegExp 0.25% more instructions.)
        let ctx = self.ctx.get();
        unsafe {
            (*ctx).limit = bt.as_mut_ptr().add(bt.len() - 4);
            (*ctx).prog = &re.prog as *const Program as *const u8;
        }
        let end =
            unsafe { (self.code.entry())(s.as_ptr(), s.len(), at, bt.as_mut_ptr().add(2), slots.as_mut_ptr(), ctx) };
        // (A runtime call the code made panicked, and the code left at
        // once, as on a bail: on with the panic, before the result is
        // read. See `jit::unwinding`; with `panic = "abort"`, nothing to
        // test.)
        crate::jit::resume_panic();
        match end {
            rx::NOMATCH => Some(false),
            rx::BAIL => {
                if bt.len() < NATIVE_STACK_MAX {
                    bt.resize(bt.len() * 2, 0);
                    *grew |= bt.len() * size_of::<usize>() > RUN_KEPT;
                }
                None
            }
            end => {
                caps[0] = Some((at, end));
                for (g, c) in caps.iter_mut().enumerate().skip(1) {
                    let k = self.caps_at + 2 * g;
                    *c = (slots[k] != rx::NONE).then(|| (slots[k], slots[k + 1]));
                }
                Some(true)
            }
        }
    }
}

impl Program {
    fn compile(re: &Regex) -> Program {
        let mut p = Program { ic: re.fold, ..Program::default() };
        p.emit(re, &re.node);
        p.code.push(Insn::Match);
        p
    }

    fn reg(&mut self) -> u32 {
        self.nregs += 1;
        (self.nregs - 1) as u32
    }

    fn here(&self) -> u32 {
        self.code.len() as u32
    }

    /// The instruction matching the single unit `n` stands for, if it does.
    fn unit(&mut self, re: &Regex, n: &Node) -> Option<Insn> {
        let ic = re.fold;
        Some(match n {
            // (Folding case, ASCII but letters match only themselves.)
            Node::Char(c) if ic != Case::Exact && (*c >= 128 || (*c as u8).is_ascii_alphabetic()) => {
                Insn::CharFold { c: *c, canon: ic.canon(*c) }
            }
            Node::Char(c) => Insn::Char(*c),
            Node::Any => Insn::Any,
            Node::Class(r, neg) | Node::Alone(r, neg) => {
                let alone = matches!(n, Node::Alone(..));
                let ascii = (0..128u16).filter(|&x| in_class(ic, r, *neg, x)).fold(0u128, |m, x| m | 1 << x);
                self.classes.push((merge_units(r), *neg, alone));
                self.folds.push(std::cell::OnceCell::new());
                let k = (self.classes.len() - 1) as u32;
                if alone { Insn::Alone { ascii, k } } else { Insn::Class { ascii, k } }
            }
            _ => return None,
        })
    }

    fn emit(&mut self, re: &Regex, n: &Node) {
        if let Some(i) = self.unit(re, n) {
            // (Backwards: the unit before here.)
            if self.backward {
                self.code.extend([Insn::Back, i, Insn::Back]);
            } else {
                self.code.push(i);
            }
            return;
        }
        match n {
            Node::Empty => {}
            Node::Char(_) | Node::Any | Node::Class(..) | Node::Alone(..) => unreachable!(),
            Node::Astral(r) => {
                self.astral.push(r.clone());
                let i = Insn::Astral((self.astral.len() - 1) as u32);
                if self.backward {
                    self.code.extend([Insn::Back, Insn::Back, i, Insn::Back, Insn::Back]);
                } else {
                    self.code.push(i);
                }
            }
            Node::Start(m) => self.code.push(Insn::Start(*m)),
            Node::End(m) => self.code.push(Insn::End(*m)),
            Node::Boundary(b, c) => self.code.push(Insn::Boundary(*b, *c)),
            Node::BackRef(g, c) if self.backward => self.code.push(Insn::BackRefBack(*g as u32, *c)),
            Node::BackRef(g, c) => self.code.push(Insn::BackRef(*g as u32, *c)),
            Node::Group(inner, None) => self.emit(re, inner),
            Node::Group(inner, Some(g)) => {
                let r = self.reg();
                self.code.push(Insn::Mark(r));
                self.emit(re, inner);
                self.code.push(if self.backward {
                    Insn::SaveBack { g: *g as u32, r }
                } else {
                    Insn::Save { g: *g as u32, r }
                });
            }
            // A lookaround of one unit (that doesn't look past itself):
            // a test of the unit there.
            Node::Look(inner, positive, behind)
                if matches!(**inner, Node::Char(_) | Node::Any | Node::Class(..))
                    && let Some(i) = self.unit(re, inner) =>
            {
                self.code.extend([Insn::Peek { negative: !positive, behind: *behind }, i]);
            }
            // A lookahead's body forwards, a lookbehind's backwards, wherever
            // they are.
            Node::Look(inner, positive, false) => {
                let at = self.code.len();
                self.code.push(Insn::Look { negative: !positive, after: 0 });
                let backward = std::mem::replace(&mut self.backward, false);
                self.emit(re, inner);
                self.backward = backward;
                self.code.push(Insn::LookEnd);
                let after = self.here();
                self.code[at] = Insn::Look { negative: !positive, after };
            }
            Node::Look(inner, positive, true) => {
                let at = self.code.len();
                self.code.push(Insn::Behind { negative: !positive, after: 0 });
                let backward = std::mem::replace(&mut self.backward, true);
                self.emit(re, inner);
                self.backward = backward;
                self.code.push(Insn::BehindEnd);
                let after = self.here();
                self.code[at] = Insn::Behind { negative: !positive, after };
            }
            Node::Alt(alts) => {
                let mut jumps = Vec::new();
                for (k, alt) in alts.iter().enumerate() {
                    let split = self.code.len();
                    if k + 1 < alts.len() {
                        self.code.push(Insn::Split(0));
                    }
                    self.emit(re, alt);
                    if k + 1 < alts.len() {
                        jumps.push(self.code.len());
                        self.code.push(Insn::Jmp(0));
                        self.code[split] = Insn::Split(self.here());
                    }
                }
                let end = self.here();
                for j in jumps {
                    self.code[j] = Insn::Jmp(end);
                }
            }
            // Backwards, the last first, unit by unit.
            Node::Seq(nodes) if self.backward => {
                for n in nodes.iter().rev() {
                    self.emit(re, n);
                }
            }
            Node::Seq(nodes) => {
                let mut k = 0;
                while k < nodes.len() {
                    // Two or more characters (case not folded): one `Str`.
                    let run = nodes[k..].iter().take_while(|n| matches!(n, Node::Char(_))).count();
                    if run >= 2 && re.fold == Case::Exact {
                        let units = nodes[k..k + run]
                            .iter()
                            .map(|n| match n {
                                Node::Char(c) => *c,
                                _ => unreachable!(),
                            })
                            .collect();
                        self.strs.push(units);
                        self.code.push(Insn::Str((self.strs.len() - 1) as u32));
                        k += run;
                    } else {
                        self.emit(re, &nodes[k]);
                        k += 1;
                    }
                }
            }
            Node::Repeat(inner, min, max, greedy, groups) => {
                // (A run goes forwards, of a unit that doesn't look past
                // itself.)
                if !self.backward
                    && !matches!(**inner, Node::Alone(..))
                    && let Some(i) = self.unit(re, inner)
                {
                    let (min, max) = (*min, *max);
                    self.code.push(if *greedy { Insn::Run { min, max } } else { Insn::LazyRun { min, max } });
                    self.code.push(i);
                    return;
                }
                // A body that can't match empty, repeated at most once or
                // without bound: no count, no empty-iteration check.
                if width(inner).0 > 0 && *min <= 1 && (*max == 1 || *max == u32::MAX) && *max >= *min {
                    if *min == 1 {
                        self.emit(re, inner);
                        if *max == 1 {
                            return;
                        }
                    }
                    let top = self.here();
                    let split = self.code.len();
                    if *greedy {
                        self.code.push(Insn::Split(0));
                    } else {
                        self.code.push(Insn::Split(split as u32 + 2));
                        self.code.push(Insn::Jmp(0));
                    }
                    if !groups.is_empty() && *max != 1 {
                        self.code.push(Insn::Clear { lo: groups.start as u32, hi: groups.end as u32 });
                    }
                    self.emit(re, inner);
                    if *max != 1 {
                        self.code.push(Insn::Jmp(top));
                    }
                    let exit = self.here();
                    if *greedy {
                        self.code[split] = Insn::Split(exit);
                    } else {
                        self.code[split + 1] = Insn::Jmp(exit);
                    }
                    return;
                }
                let (c, p) = (self.reg(), self.reg());
                self.code.push(Insn::Zero(c));
                let head = self.here();
                self.code.push(Insn::Head { c, min: *min, max: *max, greedy: *greedy, exit: 0 });
                self.code.push(Insn::Mark(p));
                if !groups.is_empty() {
                    self.code.push(Insn::Clear { lo: groups.start as u32, hi: groups.end as u32 });
                }
                self.emit(re, inner);
                self.code.push(Insn::Tail { c, p, min: *min, head });
                let exit = self.here();
                self.code[head as usize] = Insn::Head { c, min: *min, max: *max, greedy: *greedy, exit };
            }
        }
    }

    /// Whether the single-unit instruction `i` matches `c`.
    #[inline(always)]
    fn unit_matches(&self, i: Insn, c: u16) -> bool {
        match i {
            Insn::Char(x) => c == x,
            Insn::CharFold { c: x, canon } => c == x || self.ic.canon(c) == canon,
            Insn::Any => !is_line_terminator(c),
            Insn::Class { ascii, k } => {
                if c < 128 {
                    ascii >> c & 1 != 0
                } else {
                    self.class_matches(k, c)
                }
            }
            _ => unreachable!(),
        }
    }

    /// Whether class `k` has `c`, past ASCII. (Out of the matching loop:
    /// inlined there, it took Octane's RegExp 4% more instructions without
    /// the JIT.)
    #[inline(never)]
    fn class_matches(&self, k: u32, c: u16) -> bool {
        let (r, neg, _) = &self.classes[k as usize];
        // (A unit in the ranges needs no folds: they are made only for a
        // class one isn't in, if any.)
        if has_unit(r, true, c) {
            return !*neg;
        }
        match self.folds[k as usize].get_or_init(|| class_folds(self.ic, r)) {
            Some(folds) => in_class_folded(self.ic, r, folds, *neg, c),
            None => in_class_of(self.ic, r, true, Some(true), *neg, c),
        }
    }

    /// Run from `start` over `s`: whether a match begins there, its
    /// captures in `run.caps`.
    // (Not inlined into `exec_into`: its frame would make every exec's
    // setup cost more, natively run or not.)
    #[inline(never)]
    fn run(&self, s: &[u16], start: usize, run: &mut Run) -> bool {
        let Run { caps, regs, stack, .. } = run;
        caps.fill(None);
        stack.clear();
        let (mut pc, mut pos) = (0usize, start);
        loop {
            let ok = match self.code[pc] {
                i @ (Insn::Char(_) | Insn::CharFold { .. } | Insn::Any | Insn::Class { .. }) => {
                    let ok = pos < s.len() && self.unit_matches(i, s[pos]);
                    pos += 1;
                    pc += 1;
                    ok
                }
                Insn::Alone { ascii, k } => {
                    let ok = pos < s.len() && self.unit_matches(Insn::Class { ascii, k }, s[pos]) && alone(s, pos);
                    pos += 1;
                    pc += 1;
                    ok
                }
                Insn::Str(k) => {
                    let u = &self.strs[k as usize];
                    let ok = s.get(pos..pos + u.len()) == Some(&u[..]);
                    pos += u.len();
                    pc += 1;
                    ok
                }
                Insn::Astral(k) => {
                    pc += 1;
                    let ok =
                        pos + 1 < s.len() && astral_at(s, pos).is_some_and(|c| in_points(&self.astral[k as usize], c));
                    pos += 2;
                    ok
                }
                Insn::Start(m) => {
                    pc += 1;
                    pos == 0 || m && is_line_terminator(s[pos - 1])
                }
                Insn::End(m) => {
                    pc += 1;
                    pos == s.len() || m && is_line_terminator(s[pos])
                }
                Insn::Boundary(want, case) => {
                    pc += 1;
                    let a = pos > 0 && case.word(s[pos - 1]);
                    let b = pos < s.len() && case.word(s[pos]);
                    (a != b) == want
                }
                Insn::BackRef(g, case) => {
                    pc += 1;
                    match caps[g as usize] {
                        None => true,
                        Some((a, b)) => match backref_at(case, s, a, b, pos) {
                            Some(end) => {
                                pos = end;
                                true
                            }
                            None => false,
                        },
                    }
                }
                Insn::Split(to) => {
                    stack.push(Bt::Resume { pc: to, pos });
                    pc += 1;
                    true
                }
                Insn::Jmp(to) => {
                    pc = to as usize;
                    true
                }
                Insn::Mark(r) => {
                    stack.push(Bt::Reg { r, old: regs[r as usize] });
                    regs[r as usize] = pos;
                    pc += 1;
                    true
                }
                Insn::Save { g, r } => {
                    stack.push(Bt::Cap { g, old: caps[g as usize] });
                    caps[g as usize] = Some((regs[r as usize], pos));
                    pc += 1;
                    true
                }
                Insn::Clear { lo, hi } => {
                    for g in lo..hi {
                        if caps[g as usize].is_some() {
                            stack.push(Bt::Cap { g, old: caps[g as usize].take() });
                        }
                    }
                    pc += 1;
                    true
                }
                Insn::Zero(r) => {
                    stack.push(Bt::Reg { r, old: regs[r as usize] });
                    regs[r as usize] = 0;
                    pc += 1;
                    true
                }
                Insn::Head { c, min, max, greedy, exit } => {
                    let count = regs[c as usize] as u32;
                    let (more, done) = (count < max, count >= min);
                    let (body, exit) = (pc as u32 + 1, exit);
                    // Greedy: another iteration first, then out; lazy: out
                    // first.
                    let (first, second) = if greedy {
                        (more.then_some(body), done.then_some(exit))
                    } else {
                        (done.then_some(exit), more.then_some(body))
                    };
                    match (first, second) {
                        (Some(a), Some(b)) => {
                            stack.push(Bt::Resume { pc: b, pos });
                            pc = a as usize;
                            true
                        }
                        (Some(a), None) | (None, Some(a)) => {
                            pc = a as usize;
                            true
                        }
                        (None, None) => false,
                    }
                }
                Insn::Tail { c, p, min, head } => {
                    let count = regs[c as usize];
                    if pos == regs[p as usize] && count >= min as usize {
                        false
                    } else {
                        stack.push(Bt::Reg { r: c, old: count });
                        regs[c as usize] = count + 1;
                        pc = head as usize;
                        true
                    }
                }
                Insn::Run { min, max } => {
                    let unit = self.code[pc + 1];
                    let limit = (s.len() - pos.min(s.len())).min(max as usize);
                    let n = s[pos..pos + limit].iter().take_while(|&&c| self.unit_matches(unit, c)).count();
                    let min = min as usize;
                    pc += 2;
                    if n < min {
                        false
                    } else {
                        if n > min {
                            stack.push(Bt::Run { pc: pc as u32, min: min as u32, base: pos, n });
                        }
                        pos += n;
                        true
                    }
                }
                Insn::LazyRun { min, max } => {
                    let unit = self.code[pc + 1];
                    let (min, max) = (min as usize, max as usize);
                    pc += 2;
                    let ok = pos + min <= s.len() && s[pos..pos + min].iter().all(|&c| self.unit_matches(unit, c));
                    pos += min;
                    if ok && min < max {
                        stack.push(Bt::LazyRun { pc: pc as u32, max: max as u32, pos, n: min });
                    }
                    ok
                }
                Insn::Peek { negative, behind } => {
                    let unit = self.code[pc + 1];
                    let at = if behind { pos.wrapping_sub(1) } else { pos };
                    pc += 2;
                    (at < s.len() && self.unit_matches(unit, s[at])) != negative
                }
                Insn::Look { negative, after } | Insn::Behind { negative, after } => {
                    stack.push(Bt::Look(Box::new((pos, after, negative, caps.clone()))));
                    pc += 1;
                    true
                }
                Insn::Back => {
                    pc += 1;
                    match pos.checked_sub(1) {
                        Some(p) => {
                            pos = p;
                            true
                        }
                        None => false,
                    }
                }
                Insn::SaveBack { g, r } => {
                    stack.push(Bt::Cap { g, old: caps[g as usize] });
                    caps[g as usize] = Some((pos, regs[r as usize]));
                    pc += 1;
                    true
                }
                Insn::BackRefBack(g, case) => {
                    pc += 1;
                    match caps[g as usize] {
                        None => true,
                        Some((a, b)) => match backref_before(case, s, a, b, pos) {
                            Some(start) => {
                                pos = start;
                                true
                            }
                            None => false,
                        },
                    }
                }
                Insn::LookEnd | Insn::BehindEnd => {
                    // The body matched: its choice points go (a lookahead
                    // matches once), its captures stay.
                    let (at, after, negative, saved) = loop {
                        match stack.pop() {
                            Some(Bt::Look(l)) => break *l,
                            Some(_) => {}
                            None => unreachable!("a lookahead's end without its start"),
                        }
                    };
                    if negative {
                        *caps = saved;
                        false
                    } else {
                        stack.push(Bt::Caps(Box::new(saved)));
                        (pc, pos) = (after as usize, at);
                        true
                    }
                }
                Insn::Match => {
                    caps[0] = Some((start, pos));
                    return true;
                }
            };
            if ok {
                continue;
            }
            // Backtrack: undo down to the latest choice point.
            loop {
                match stack.pop() {
                    None => return false,
                    Some(Bt::Resume { pc: to, pos: at }) => {
                        (pc, pos) = (to as usize, at);
                        break;
                    }
                    Some(Bt::Reg { r, old }) => regs[r as usize] = old,
                    Some(Bt::Cap { g, old }) => caps[g as usize] = old,
                    Some(Bt::Run { pc: to, min, base, n }) => {
                        let n = n - 1;
                        if n > min as usize {
                            stack.push(Bt::Run { pc: to, min, base, n });
                        }
                        (pc, pos) = (to as usize, base + n);
                        break;
                    }
                    Some(Bt::LazyRun { pc: to, max, pos: at, n }) => {
                        let unit = self.code[to as usize - 1];
                        if at < s.len() && self.unit_matches(unit, s[at]) {
                            if n + 1 < max as usize {
                                stack.push(Bt::LazyRun { pc: to, max, pos: at + 1, n: n + 1 });
                            }
                            (pc, pos) = (to as usize, at + 1);
                            break;
                        }
                    }
                    // The body failed.
                    Some(Bt::Look(l)) => {
                        let (at, after, negative, _) = *l;
                        if negative {
                            (pc, pos) = (after as usize, at);
                            break;
                        }
                    }
                    Some(Bt::Caps(saved)) => *caps = *saved,
                }
            }
        }
    }
}

/// The matcher `Program` replaced, over the pattern's tree, passing
/// continuations: the tests check the interpreter against it.
#[cfg(test)]
mod reference {
    use super::*;

    impl Regex {
        /// [`Regex::exec`], by the reference matcher.
        pub(super) fn exec_reference(&self, s: &[u16], start: usize) -> Option<Captures> {
            let mut m = Matcher { re: self, s, caps: vec![None; self.groups] };
            // At every position (no skipping, which `exec` does).
            (start..=s.len()).find(|&at| {
                for c in m.caps.iter_mut() {
                    *c = None;
                }
                m.node(&self.node, at, &mut |m, end| {
                    m.caps[0] = Some((at, end));
                    true
                })
            })?;
            Some(m.caps)
        }
    }

    struct Matcher<'a> {
        re: &'a Regex,
        s: &'a [u16],
        caps: Captures,
    }

    type K<'k, 'a> = &'k mut dyn FnMut(&mut Matcher<'a>, usize) -> bool;

    impl<'a> Matcher<'a> {
        fn eq(&self, a: u16, b: u16) -> bool {
            eq(self.re.fold, a, b)
        }

        fn in_class(&self, ranges: &[(u16, u16)], neg: bool, c: u16) -> bool {
            in_class(self.re.fold, ranges, neg, c)
        }

        fn node(&mut self, n: &Node, i: usize, k: K<'_, 'a>) -> bool {
            let s = self.s;
            match n {
                Node::Empty => k(self, i),
                Node::Char(c) => i < s.len() && self.eq(s[i], *c) && k(self, i + 1),
                Node::Any => i < s.len() && !is_line_terminator(s[i]) && k(self, i + 1),
                Node::Class(r, neg) => i < s.len() && self.in_class(r, *neg, s[i]) && k(self, i + 1),
                Node::Alone(r, neg) => i < s.len() && self.in_class(r, *neg, s[i]) && alone(s, i) && k(self, i + 1),
                Node::Astral(r) => astral_at(s, i).is_some_and(|c| in_points(r, c)) && k(self, i + 2),
                Node::Start(m) => (i == 0 || (*m && is_line_terminator(s[i - 1]))) && k(self, i),
                Node::End(m) => (i == s.len() || (*m && is_line_terminator(s[i]))) && k(self, i),
                Node::Boundary(want, case) => {
                    let a = i > 0 && case.word(s[i - 1]);
                    let b = i < s.len() && case.word(s[i]);
                    ((a != b) == *want) && k(self, i)
                }
                Node::Group(inner, None) => self.node(inner, i, k),
                Node::Group(inner, Some(g)) => {
                    let g = *g;
                    self.node(inner, i, &mut |m, j| {
                        let prev = m.caps[g];
                        m.caps[g] = Some((i, j));
                        if k(m, j) {
                            return true;
                        }
                        m.caps[g] = prev;
                        false
                    })
                }
                Node::Look(inner, positive, behind) => {
                    let saved = self.caps.clone();
                    // (A lookbehind's body forwards from each start, the nearest
                    // first: its captures not the spec's, which `Program`'s
                    // matches backwards, `Insn::Back`.)
                    let found = if *behind {
                        (0..=i).rev().any(|k| self.node(inner, k, &mut |_, end| end == i))
                    } else {
                        self.node(inner, i, &mut |_, _| true)
                    };
                    if found == *positive {
                        if k(self, i) {
                            return true;
                        }
                    }
                    self.caps = saved;
                    false
                }
                Node::BackRef(g, case) => {
                    let Some((a, b)) = self.caps.get(*g).copied().flatten() else {
                        return k(self, i);
                    };
                    backref_at(*case, s, a, b, i).is_some_and(|end| k(self, end))
                }
                // A failed match leaves the captures as they were (a group
                // restores its own when `k` fails), so nothing is saved here.
                Node::Alt(alts) => alts.iter().any(|alt| self.node(alt, i, k)),
                Node::Seq(nodes) => self.seq(nodes, i, k),
                Node::Repeat(inner, min, max, greedy, groups) => {
                    self.repeat(inner, *min, *max, *greedy, groups, 0, i, k)
                }
            }
        }

        fn seq(&mut self, nodes: &[Node], i: usize, k: K<'_, 'a>) -> bool {
            match nodes {
                [] => k(self, i),
                [n] => self.node(n, i, k),
                [n, rest @ ..] => self.node(n, i, &mut |m, j| m.seq(rest, j, k)),
            }
        }

        /// `inner` repeated `count` times so far, from `i`.
        #[allow(clippy::too_many_arguments)]
        fn repeat(
            &mut self,
            inner: &Node,
            min: u32,
            max: u32,
            greedy: bool,
            groups: &std::ops::Range<usize>,
            count: u32,
            i: usize,
            k: K<'_, 'a>,
        ) -> bool {
            // A single character or class repeated greedily: count the run,
            // then try the rest from the longest down (no recursion per char).
            if greedy && let Some(len) = self.single_run(inner, i, max - count) {
                let mut n = len;
                loop {
                    if count + n as u32 >= min && k(self, i + n) {
                        return true;
                    }
                    if n == 0 {
                        return false;
                    }
                    n -= 1;
                }
            }
            // Each iteration starts with the groups inside cleared, and puts
            // them back if it fails (a failed match changes no captures).
            let more = |m: &mut Self, k: K<'_, 'a>| {
                if count >= max {
                    return false;
                }
                let saved = (!groups.is_empty()).then(|| m.caps[groups.clone()].to_vec());
                m.caps[groups.clone()].fill(None);
                let found = m.node(inner, i, &mut |m, j| {
                    // An empty iteration past the minimum ends the loop.
                    if j == i && count >= min {
                        return false;
                    }
                    m.repeat(inner, min, max, greedy, groups, count + 1, j, k)
                });
                if !found && let Some(saved) = saved {
                    m.caps[groups.clone()].copy_from_slice(&saved);
                }
                found
            };
            if greedy {
                more(self, k) || (count >= min && k(self, i))
            } else {
                (count >= min && k(self, i)) || more(self, k)
            }
        }

        /// For a node matching one code unit with no captures: how many in a
        /// row match from `i` (at most `max`).
        fn single_run(&self, n: &Node, i: usize, max: u32) -> Option<usize> {
            let s = self.s;
            let one = |c: u16| match n {
                Node::Char(x) => self.eq(c, *x),
                Node::Any => !is_line_terminator(c),
                Node::Class(r, neg) => self.in_class(r, *neg, c),
                _ => unreachable!(),
            };
            if !matches!(n, Node::Char(_) | Node::Any | Node::Class(..)) {
                return None;
            }
            let limit = (s.len() - i).min(max as usize);
            Some(s[i..i + limit].iter().take_while(|&&c| one(c)).count())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An `exec` that backtracked deep leaves its stacks no larger than
    /// [`RUN_KEPT`], native code's or the interpreter's, and the next match
    /// is still right.
    #[test]
    fn deep_backtracking_leaves_small_stacks() {
        // (Sticky: one attempt, from 0; at every position it would take
        // quadratic time.)
        let re = Regex::new("(?:a|b)*c", "y").unwrap();
        let long: Vec<u16> = "ab".repeat(200_000).encode_utf16().collect();
        for _ in 0..native_after().min(64) + 2 {
            assert!(re.exec(&long, 0).is_none());
            let run = re.run.borrow();
            assert!(run.bt.capacity() * size_of::<usize>() <= RUN_KEPT, "{}", run.bt.capacity());
            assert!(run.stack.capacity() * size_of::<Bt>() <= RUN_KEPT, "{}", run.stack.capacity());
        }
        let hit: Vec<u16> = "ababc".encode_utf16().collect();
        assert_eq!(re.exec(&hit, 0).map(|c| c[0]), Some(Some((0, 5))));
    }

    fn find(p: &str, f: &str, s: &str) -> Option<Vec<Option<String>>> {
        let re = Regex::new(p, f).unwrap();
        let u: Vec<u16> = s.encode_utf16().collect();
        re.exec(&u, 0).map(|caps| caps.iter().map(|c| c.map(|(a, b)| String::from_utf16_lossy(&u[a..b]))).collect())
    }

    #[test]
    fn matches_what_ecmascript_does() {
        let one = |p, f, s| find(p, f, s).map(|c| c[0].clone().unwrap());
        assert_eq!(one("a+b", "", "xaab").as_deref(), Some("aab"));
        assert_eq!(one("^\\s+|\\s+$", "", "  x").as_deref(), Some("  "));
        assert_eq!(one("[\\d.]+\\sTf", "", "12.5 Tf").as_deref(), Some("12.5 Tf"));
        assert_eq!(one("a.*?b", "", "aXbYb").as_deref(), Some("aXb"));
        assert_eq!(one("a.*b", "", "aXbYb").as_deref(), Some("aXbYb"));
        assert_eq!(one("(a|ab)(c|bcd)(d*)", "", "abcd").as_deref(), Some("abcd"));
        assert_eq!(one("\\bfoo\\b", "", "a foo b").as_deref(), Some("foo"));
        assert_eq!(one("FOO", "i", "a foo").as_deref(), Some("foo"));
        assert_eq!(one("^b", "m", "a\nb").as_deref(), Some("b"));
        assert_eq!(one("x(?=y)", "", "xzxy").as_deref(), Some("x"));
        assert_eq!(one("x(?!y)", "", "xyxz").as_deref(), Some("x"));
        assert_eq!(one("(\\w)\\1", "", "abccd").as_deref(), Some("cc"));
        assert_eq!(one("a{2,3}", "", "aaaa").as_deref(), Some("aaa"));
        assert_eq!(one("[^a-c]+", "", "abcxyzab").as_deref(), Some("xyz"));
        assert_eq!(one("\\\\", "", "a\\b").as_deref(), Some("\\"));
        assert_eq!(one("q", "", "abc"), None);
        let c = find("(\\w+)@(\\w+)\\.com", "", "mail bob@site.com now").unwrap();
        assert_eq!(c[1].as_deref(), Some("bob"));
        assert_eq!(c[2].as_deref(), Some("site"));
        assert_eq!(find("(a)|(b)", "", "b").unwrap()[1], None);
        // A repetition's iteration clears the groups inside it.
        assert_eq!(find("((a)|b)+", "", "ab").unwrap()[2], None);
        assert_eq!(
            find("(z)((a+)?(b+)?(c))*", "", "zaacbbbcac").unwrap()[3..],
            [Some("a".into()), None, Some("c".into())]
        );
        assert_eq!(find("(?:(a)|b)*", "", "ab").unwrap()[1], None);
        assert_eq!(find("(a)*", "", "b").unwrap()[1], None);
        assert_eq!(find("(?:(a)|(b))+?c", "", "abc").unwrap()[1..], [None, Some("b".into())]);
    }

    /// A long match takes no native stack per character (the reference
    /// matcher overflows the stack on these).
    #[test]
    fn long_matches_dont_recurse() {
        assert_eq!(std::mem::size_of::<Bt>(), 32);
        let s: Vec<u16> = "ab".repeat(1 << 20).encode_utf16().collect();
        let all = Some((0, s.len()));
        assert_eq!(Regex::new("^(?:a|b)*$", "").unwrap().exec(&s, 0).unwrap()[0], all);
        let c = Regex::new("^(ab)+$", "").unwrap().exec(&s, 0).unwrap();
        assert_eq!((c[0], c[1]), (all, Some((s.len() - 2, s.len()))));
    }

    /// The interpreter finds what the reference matcher does, on random
    /// patterns and strings, from every position.
    #[test]
    fn the_interpreter_agrees_with_the_reference() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        fn pattern(rand: &mut dyn FnMut(usize) -> usize, depth: u32) -> String {
            let atoms = ["a", "b", "c", "A", ".", "[ab]", "[^a]", "[a-c]", "\\d", "\\w", "\\s", "\\n"];
            let atom = |rand: &mut dyn FnMut(usize) -> usize| atoms[rand(atoms.len())].to_string();
            let quant = |rand: &mut dyn FnMut(usize) -> usize, a: String| {
                let q = ["*", "+", "?", "{0,2}", "{1,3}", "{2}", "{2,}", ""][rand(8)];
                let lazy = if !q.is_empty() && rand(3) == 0 { "?" } else { "" };
                format!("{a}{q}{lazy}")
            };
            if depth == 0 {
                let a = atom(rand);
                return quant(rand, a);
            }
            match rand(12) {
                0 | 1 => {
                    let a = atom(rand);
                    quant(rand, a)
                }
                2 => {
                    let a = format!("({})", pattern(rand, depth - 1));
                    quant(rand, a)
                }
                3 => {
                    let a = format!("(?:{})", pattern(rand, depth - 1));
                    quant(rand, a)
                }
                4 => format!("(?={})", pattern(rand, depth - 1)),
                5 => format!("(?!{})", pattern(rand, depth - 1)),
                6 => format!("{}|{}", pattern(rand, depth - 1), pattern(rand, depth - 1)),
                7 => ["^", "$", "\\b", "\\B"][rand(4)].to_string(),
                8 => format!("\\{}", 1 + rand(3)),
                _ => format!("{}{}", pattern(rand, depth - 1), pattern(rand, depth - 1)),
            }
        }
        let (mut tried, mut matched, mut native) = (0, 0, 0);
        for k in 0..20_000 {
            let p = pattern(&mut rand, 3);
            let f = ["", "i", "m", "im"][rand(4)];
            let Ok(re) = Regex::new(&p, f) else { continue };
            // Every other pattern as native code, when it compiles.
            if k % 2 == 0 {
                let n = Native::compile(&re);
                native += n.is_some() as usize;
                let _ = re.native.set(n);
            }
            for _ in 0..4 {
                let len = if rand(4) == 0 { rand(24) } else { rand(9) };
                let s: Vec<u16> = (0..len).map(|_| b"abcA1 \n_"[rand(8)] as u16).collect();
                for start in 0..=s.len() {
                    let want = re.exec_reference(&s, start);
                    matched += want.is_some() as usize;
                    tried += 1;
                    assert_eq!(re.exec(&s, start), want, "/{p}/{f} on {:?} from {start}", String::from_utf16_lossy(&s));
                }
            }
        }
        // Both ways, often; native code, often.
        assert!(matched > tried / 4 && matched < tried * 3 / 4, "{matched} of {tried}");
        assert!(native > 5000, "{native} compiled");
    }

    /// `exec` skips the places the pattern's leading run and its first
    /// units rule out, and tests a lookaround of one unit in place: the
    /// matches are the reference's, which tries everywhere.
    #[test]
    fn skipped_places_have_no_match() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        fn piece(rand: &mut dyn FnMut(usize) -> usize, depth: u32) -> String {
            let atoms = ["a", "b", "@", "\\.", "[ab]", "[^a]", "[a-c1]", "\\d", "\\w", ".", "é", "[b-é]"];
            let atom = atoms[rand(atoms.len())];
            match rand(if depth == 0 { 6 } else { 14 }) {
                0 | 1 => atom.to_string(),
                2 => format!("{atom}{}", ["*", "+", "{2,}", "{1,2}", "+?", "?"][rand(6)]),
                3 => format!("(?{}{atom})", ["=", "!", "<=", "<!"][rand(4)]),
                4 => ["^", "$", "\\b", "\\B"][rand(4)].to_string(),
                5 => format!("{atom}{atom}"),
                6 | 7 => format!("(?:{}|{})", piece(rand, depth - 1), piece(rand, depth - 1)),
                8 => format!("({}){}", piece(rand, depth - 1), ["", "*", "+", "{2,3}", "?"][rand(5)]),
                9 => format!("(?{}{})", ["=", "!"][rand(2)], piece(rand, depth - 1)),
                // (No group in one behind: the reference loses a repeated
                // one's capture there.)
                12 => format!("(?{}{}{})", ["<=", "<!"][rand(2)], piece(rand, 0), piece(rand, 0)),
                10 => format!("\\{}", 1 + rand(2)),
                _ => format!("{}{}", piece(rand, depth - 1), piece(rand, depth - 1)),
            }
        }
        let (mut tried, mut matched, mut leads, mut windows, mut peeks) = (0, 0, 0, 0, 0);
        for k in 0..20_000 {
            // Often a run first, as `lead` wants.
            let head = ["", "[ab]+", "\\w*", "a{2,}", "(?:[ab]+|@)", "(b+|1)"][rand(6)];
            let p = format!("{head}{}{}", piece(&mut rand, 2), piece(&mut rand, 2));
            let f = ["", "i", "m", "u", "iu", "s"][rand(6)];
            let Ok(re) = Regex::new(&p, f) else { continue };
            leads += re.lead.is_some() as usize;
            windows += re.window.is_some() as usize;
            peeks += re.prog.code.iter().any(|i| matches!(i, Insn::Peek { .. })) as usize;
            if k % 2 == 0 {
                let _ = re.native.set(Native::compile(&re));
            }
            for _ in 0..4 {
                let len = if rand(3) == 0 { rand(40) } else { rand(12) };
                let s: Vec<u16> =
                    (0..len).map(|_| [97, 98, 97, 98, 99, 49, 64, 46, 32, 10, 0xE9, 0xC9][rand(12)]).collect();
                for start in [0, rand(len + 1)] {
                    let want = re.exec_reference(&s, start);
                    matched += want.is_some() as usize;
                    tried += 1;
                    assert_eq!(re.exec(&s, start), want, "/{p}/{f} on {:?} from {start}", String::from_utf16_lossy(&s));
                }
            }
        }
        assert!(matched > tried / 8 && matched < tried * 7 / 8, "{matched} of {tried}");
        assert!(leads > 1000 && windows > 3000 && peeks > 1000, "{leads} leads, {windows} windows, {peeks} peeks");
        // What they are, on patterns as written.
        let re = |p: &str, f: &str| Regex::new(p, f).unwrap();
        assert!(re("[\\w.]+@x", "").lead.is_some());
        assert!(re("(?:[a-z]+(?:\\.[a-z]+)*|\"q\")@", "i").lead.is_some());
        assert!(re("(?:[a-z]+|a)@", "").lead.is_none());
        assert!(re("(?:[a-z]+|\\b)@", "").lead.is_none());
        assert!(re("([a-z]+)@\\1", "").lead.is_none());
        assert!(re("[a-z]+?@", "").lead.is_none());
        assert!(re("[a-z]{1,9}@", "").lead.is_none());
        assert_eq!(re("(?:\\d{1,3}\\.){3}\\d", "").window.as_ref().map(|w| w.len), Some(7));
        assert_eq!(re("ab?c|x\\d\\dy", "").window.as_ref().map(|w| w.len), Some(2));
        assert!(re("a?", "").window.is_none());
        let w = re("(?:\\d{1,3}\\.){3}\\d", "").window.unwrap();
        let u: Vec<u16> = "ab cdefgh1.2.3.4".encode_utf16().collect();
        assert_eq!(w.skip(&u, 0), Some(7));
        assert_eq!(w.skip(&u, 9), Some(0));
        assert_eq!(w.skip(&u, 10), None);
        // Nested repetitions: analyzed in time linear in their depth.
        let nested = |n: usize, q: &str| format!("a{}b{}c", "(?:".repeat(n), format!("{q})").repeat(n));
        let t = std::time::Instant::now();
        assert_eq!(re(&nested(40, "*"), "").window.as_ref().map(|w| w.len), Some(2));
        assert_eq!(re(&nested(40, "?"), "").window.as_ref().map(|w| w.len), Some(2));
        assert_eq!(re(&nested(40, "{2}"), "").window.as_ref().map(|w| w.len), Some(WINDOW));
        assert_eq!(re(&nested(40, "{2,3}"), "").window.as_ref().map(|w| w.len), Some(WINDOW));
        assert_eq!(re(&nested(2, "{2}"), "").window.as_ref().map(|w| w.len), Some(6));
        assert_eq!(re(&nested(2, "{1,2}"), "").window.as_ref().map(|w| w.len), Some(3));
        assert!(t.elapsed() < std::time::Duration::from_secs(1), "{:?}", t.elapsed());
    }

    /// A pattern whose code is larger than its short branches reach
    /// compiles, through veneers, and matches as the reference does: on
    /// arm64, 6,000 units take over 1 MiB, and every piece's `b.cond` goes
    /// to the failure piece at the end.
    #[test]
    fn a_pattern_past_the_branch_reach_compiles() {
        let re = Regex::new(&"[a-c]b".repeat(6000), "").unwrap();
        let n = Native::compile(&re);
        assert!(n.is_some(), "the pattern did not compile");
        let _ = re.native.set(n);
        let all: Vec<u16> = "ab".repeat(6000).encode_utf16().collect();
        let mut miss = all.clone();
        miss[11_000] = 'x' as u16;
        for s in [&all, &miss] {
            for start in [0, 1] {
                assert_eq!(re.exec(s, start), re.exec_reference(s, start));
            }
        }
        assert_eq!(re.exec(&all, 0).unwrap()[0], Some((0, 12_000)));
    }

    /// Native code leaves an attempt to the interpreter when its stack
    /// fills, or when a unit past ASCII needs case folding.
    #[test]
    fn native_code_bails_to_the_interpreter() {
        let native = |p: &str, f: &str| {
            let re = Regex::new(p, f).unwrap();
            let n = Native::compile(&re);
            assert!(n.is_some(), "/{p}/ compiles");
            let _ = re.native.set(n);
            re
        };
        let s: Vec<u16> = "ab".repeat(1 << 20).encode_utf16().collect();
        let all = Some((0, s.len()));
        assert_eq!(native("^(?:a|b)*$", "").exec(&s, 0).unwrap()[0], all);
        let c = native("^(ab)+$", "").exec(&s, 0).unwrap();
        assert_eq!((c[0], c[1]), (all, Some((s.len() - 2, s.len()))));
        let u = |s: &str| s.encode_utf16().collect::<Vec<u16>>();
        assert_eq!(native("xé+y", "i").exec(&u("_XÉéY"), 0).unwrap()[0], Some((1, 5)));
        assert_eq!(native("[à-ï]+", "i").exec(&u("aÀÉé"), 0).unwrap()[0], Some((1, 4)));
        assert_eq!(native("[à-ï]+", "").exec(&u("aÀÉé"), 0).unwrap()[0], Some((3, 4)));
        assert_eq!(native("\\s+", "").exec(&u("a\u{a0}\u{2028} b"), 0).unwrap()[0], Some((1, 4)));
    }

    /// In `u` mode, native code for `.`, `\W` and negated classes, which
    /// match a pair whole or a unit that is no pair's half (`Node::Alone`,
    /// bailing at a surrogate), and the interpreter match as the reference
    /// matcher does, backtracking and in lookbehinds too, on text of pairs,
    /// lone halves and ASCII. (Whether a half is alone, all three ask
    /// `alone`: `tests/scripts/` has the cases.)
    #[test]
    fn unicode_units_never_split_pairs() {
        let mut seed = 0x2545_f491_4f6c_dd1du64;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let atoms = [".", "\\W", "\\S", "\\D", "[^a]", "[^\\ud83d]", "[^\\ude00]", "a", ",", "(.)", "\\B", "\\b"];
        let quants = ["", "", "*", "+", "?", "{2,}", "*?", "+?"];
        let units = [b'a' as u16, b',' as u16, 0xD83D, 0xDE00, 0xD83D, 0xDE00];
        let (mut tried, mut matched) = (0, 0);
        for k in 0..4000 {
            let mut p: String = (0..1 + rand(3))
                .map(|_| format!("{}{}", atoms[rand(atoms.len())], quants[rand(quants.len())]))
                .collect();
            match rand(4) {
                0 => p = format!("a(?<={p})"),
                1 => p = format!("(?<!{p}),"),
                _ => {}
            }
            let f = ["u", "ui", "us", "uy"][rand(4)];
            let Ok(re) = Regex::new(&p, f) else { continue };
            if k % 2 == 0 {
                let _ = re.native.set(Native::compile(&re));
            }
            for _ in 0..4 {
                let s: Vec<u16> = (0..rand(9)).map(|_| units[rand(units.len())]).collect();
                for start in 0..=s.len() {
                    // (The first place a match begins at: not between a
                    // pair's halves, past `start`, where a search doesn't
                    // try.)
                    let inside = |at: usize| at > start && at < s.len() && astral_at(&s, at - 1).is_some();
                    let last = if re.sticky { start } else { s.len() };
                    let want = (start..=last)
                        .filter(|&at| !inside(at))
                        .find_map(|at| re.exec_reference(&s, at).filter(|c| c[0].unwrap().0 == at));
                    matched += want.is_some() as usize;
                    tried += 1;
                    assert_eq!(re.exec(&s, start).map(|c| c[0]), want.map(|c| c[0]), "/{p}/{f} on {s:x?} from {start}");
                }
            }
        }
        assert!(matched > tried / 8 && matched < tried * 7 / 8, "{matched} of {tried}");
    }

    /// `find` (eight positions at a time) finds what a scan of every
    /// position does: needles of 1 to 5 units, from every start, matches
    /// near the ends included.
    #[test]
    fn find_agrees_with_a_scan() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        let mut rand = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        for _ in 0..3000 {
            let s: Vec<u16> = (0..rand(40)).map(|_| b"aab\xe9"[rand(4)] as u16).collect();
            let needle: Vec<u16> = (0..1 + rand(5)).map(|_| b"aab\xe9"[rand(4)] as u16).collect();
            for from in 0..=s.len() + 1 {
                let want =
                    (from..s.len().saturating_sub(needle.len() - 1)).find(|&i| s[i..i + needle.len()] == *needle);
                assert_eq!(super::find(&s, &needle, from), want, "{s:?} {needle:?} from {from}");
            }
        }
    }

    /// Where `exec` starts trying (`Regex::starts`) doesn't change what it
    /// finds.
    #[test]
    fn skipping_to_where_a_match_can_start() {
        let at = |p: &str, f: &str, s: &str, start: usize| {
            let re = Regex::new(p, f).unwrap();
            let u: Vec<u16> = s.encode_utf16().collect();
            re.exec(&u, start).map(|c| c[0].unwrap())
        };
        assert!(matches!(Regex::new("^a|^b", "").unwrap().starts, Starts::Anchored));
        // A literal every match contains: tried only up to where the part
        // before it can reach.
        let nd = Regex::new("(^|[^x])ab+cde", "").unwrap().needle.unwrap();
        assert_eq!((nd.units.len(), nd.min, nd.max), (3, 2, None));
        let nd = Regex::new("[ab]?\\d{2,3}xyz", "").unwrap().needle.unwrap();
        assert_eq!((nd.units.len(), nd.min, nd.max), (3, 2, Some(4)));
        assert!(Regex::new("abc", "i").unwrap().needle.is_none());
        assert!(Regex::new("a|bc", "").unwrap().needle.is_none());
        assert_eq!(at("(^|[^x])ab", "", "xab_ab", 0), Some((3, 6)));
        assert_eq!(at("(^|[^x])ab", "", "abxab", 0), Some((0, 2)));
        assert_eq!(at("(^|[^x])ab", "", "xabxab", 0), None);
        assert_eq!(at("\\d+px", "", "1p 22px 3px", 0), Some((3, 7)));
        assert_eq!(at("\\d+px", "", "1p 22px 3px", 6), Some((8, 11)));
        assert_eq!(at("\\d{2}px", "", "123456px", 0), Some((4, 8)));
        assert_eq!(at("(a)\\1bc", "", "aabc", 0), Some((0, 4)));
        assert_eq!(at("x.*yz", "", "x1yzyz", 1), None);
        assert_eq!(at("ab", "", "a", 0), None);
        assert!(matches!(Regex::new("a*", "").unwrap().starts, Starts::Anywhere));
        assert!(matches!(Regex::new("(a)\\1", "").unwrap().starts, Starts::Units { .. }));
        assert!(matches!(Regex::new("(a)|\\1b", "").unwrap().starts, Starts::Anywhere));
        assert!(matches!(
            Regex::new("[xy]z", "").unwrap().starts,
            Starts::Units { other: false, few: Some((_, 2)), .. }
        ));
        assert!(matches!(Regex::new("[a-e]z", "").unwrap().starts, Starts::Units { few: None, .. }));
        // Folding case: an ASCII unit or class begins no match past ASCII;
        // a needle of units that fold to none but themselves.
        assert!(matches!(Regex::new("#|[x-z]", "i").unwrap().starts, Starts::Units { other: false, few: None, .. }));
        let nd = Regex::new("\\s?;\\s?", "").unwrap().needle.unwrap();
        assert_eq!((nd.units.len(), nd.min, nd.max), (1, 0, Some(1)));
        assert!(Regex::new("x?;", "").unwrap().needle.is_none());
        assert_eq!(at("\\s?;\\s?", "", "a ;b; c", 3), Some((4, 6)));
        let nd = Regex::new("##yv16##", "i").unwrap().needle.unwrap();
        assert_eq!((nd.units.len(), nd.min, nd.max), (4, 4, Some(4)));
        assert!(Regex::new("ab", "i").unwrap().needle.is_none());
        assert_eq!(at("##yv16##", "i", "##yv16#x##YV16##", 0), Some((8, 16)));
        assert_eq!(at("[#é]", "i", "aÉ#", 0), Some((1, 2)));
        assert_eq!(at("[xy]z", "", "xxyyyyyyyyyyyyyyyyyyyyzz", 0), Some((21, 23)));
        // `^`: at 0 only, or after a line terminator with `m`.
        assert_eq!(at("^b", "", "ab", 0), None);
        assert_eq!(at("^a", "", "aa", 1), None);
        assert_eq!(at("^b", "m", "a\nb\rb", 1), Some((2, 3)));
        assert_eq!(at("^b", "m", "a\nb\rb", 3), Some((4, 5)));
        assert_eq!(at("^b", "m", "a\nc", 0), None);
        assert_eq!(at("^$", "m", "a\n", 0), Some((2, 2)));
        // The units a match begins with.
        assert_eq!(at("[xy]z", "", "axzyz", 2), Some((3, 5)));
        assert_eq!(at("b", "i", "aB", 0), Some((1, 2)));
        assert_eq!(at("[^a]", "", "aa\u{e9}", 0), Some((2, 3)));
        assert_eq!(at("\u{e9}", "i", "a\u{c9}", 0), Some((1, 2)));
        assert_eq!(at("[a-z]+", "i", "12XY", 0), Some((2, 4)));
        assert_eq!(at("(?=b)\\w", "", "ab", 0), Some((1, 2)));
        assert_eq!(at("x?y", "", "aay", 0), Some((2, 3)));
        assert_eq!(at("(a|)b", "", "cb", 0), Some((1, 2)));
        assert_eq!(at("\\bc", "", "a c", 0), Some((2, 3)));
        assert_eq!(at("q", "", "abc", 0), None);
        // Matches that can be empty: anywhere, the end included.
        assert_eq!(at("x*", "", "ab", 1), Some((1, 1)));
        assert_eq!(at("$", "", "ab", 0), Some((2, 2)));
    }
}
