//! An ordered list of names, looked up by name.
//!
//! The code generator asks of every reference whether a function declares
//! the name, keeps it in its scope object, has it as an upvalue…, and of
//! every declaration whether it repeats one. Scanning a list for each is
//! fastest while the list is short, and quadratic in a generated or
//! bundled script, whose one scope may declare thousands.

use crate::jit::HashMap;

/// Names in order, and past [`Names::SCANNED`] of them, where each is.
/// Repeats are kept, and found at the first (but see [`Names::add`]).
#[derive(Clone, Default)]
pub(super) struct Names<'a> {
    list: Vec<&'a str>,
    /// (Boxed: most functions' lists have none.)
    index: Option<Box<HashMap<&'a str, usize>>>,
}

#[cfg(test)]
thread_local! {
    /// Names looked at by the scans, on this thread.
    pub(super) static SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

impl<'a> Names<'a> {
    /// The longest list scanned. (A scan compares lengths before bytes: of
    /// this many, it costs about what hashing a name does.)
    const SCANNED: usize = 16;

    #[inline]
    pub fn push(&mut self, name: &'a str) {
        let at = self.list.len();
        self.list.push(name);
        match &mut self.index {
            Some(index) => {
                index.entry(name).or_insert(at);
            }
            None if at >= Self::SCANNED => self.reindex(),
            None => {}
        }
    }

    /// [`push`](Self::push), unless it is there.
    #[inline]
    pub fn add(&mut self, name: &'a str) {
        if !self.contains(&name) {
            self.push(name);
        }
    }

    /// Where `name` is first.
    #[inline]
    pub fn position(&self, name: &str) -> Option<usize> {
        if let Some(index) = &self.index {
            return index.get(name).copied();
        }
        #[cfg(test)]
        SCANS.with(|c| c.set(c.get() + self.list.len()));
        self.list.iter().position(|&n| n == name)
    }

    #[inline]
    pub fn contains(&self, name: &&str) -> bool {
        self.position(name).is_some()
    }

    pub fn retain(&mut self, keep: impl FnMut(&&'a str) -> bool) {
        self.list.retain(keep);
        self.reindex();
    }

    pub fn into_vec(self) -> Vec<&'a str> {
        self.list
    }

    fn reindex(&mut self) {
        self.index = (self.list.len() > Self::SCANNED).then(|| {
            // (Room to double: most lists are still growing.)
            let mut index = HashMap::with_capacity_and_hasher(2 * self.list.len(), Default::default());
            for (at, &n) in self.list.iter().enumerate() {
                index.entry(n).or_insert(at);
            }
            Box::new(index)
        });
    }
}

impl<'a> From<Vec<&'a str>> for Names<'a> {
    fn from(list: Vec<&'a str>) -> Self {
        let mut names = Names { list, index: None };
        names.reindex();
        names
    }
}

impl<'a> FromIterator<&'a str> for Names<'a> {
    fn from_iter<I: IntoIterator<Item = &'a str>>(names: I) -> Self {
        names.into_iter().collect::<Vec<_>>().into()
    }
}

impl<'a> Extend<&'a str> for Names<'a> {
    fn extend<I: IntoIterator<Item = &'a str>>(&mut self, names: I) {
        names.into_iter().for_each(|n| self.push(n));
    }
}

impl<'a> std::ops::Deref for Names<'a> {
    type Target = [&'a str];

    fn deref(&self) -> &[&'a str] {
        &self.list
    }
}

#[cfg(test)]
mod tests {
    use super::{Names, SCANS};

    #[test]
    fn finds_the_first_of_each_name_at_any_length() {
        let all: Vec<String> = (0..40).map(|i| format!("n{}", i % 30)).collect();
        let mut names = Names::default();
        for (i, n) in all.iter().enumerate() {
            names.push(n);
            assert_eq!(names.position(n), Some(i % 30), "pushed {}", i + 1);
            assert_eq!(names.position("other"), None);
        }
        names.add("n3");
        assert_eq!(names.len(), 40);
        names.retain(|n| *n != "n0");
        assert_eq!((names.position("n0"), names.position("n1")), (None, Some(0)));
        names.retain(|n| n.len() == 2);
        assert_eq!((names.len(), names.position("n9"), names.position("n10")), (18, Some(8), None));
    }

    /// Generating the code of a scope of many names looks at a number of
    /// them that grows with the scope, not with its square. (A count, not a
    /// time, and of [`Names::position`] alone: a scan of the list it derefs
    /// to isn't counted, nor the parser's. `scripts/compile-scaling.py`
    /// measures all.)
    #[test]
    fn a_scope_of_many_names_is_scanned_in_linear_time() {
        let vars = |n: usize| (0..n).map(|i| format!("var x{i} = {i}; x{i} = x{i} + 1;\n")).collect::<String>();
        let lets = |n: usize| (0..n).map(|i| format!("let x{i} = {i};\n")).collect::<String>();
        let fns = |n: usize| {
            (0..n).map(|i| format!("function g{i}(a) {{ return a ? g{}(a - 1) : i; }}\n", i / 2)).collect::<String>()
        };
        let shapes: [(&str, &dyn Fn(usize) -> String); 6] = [
            ("vars", &|n| format!("function f() {{ {} }}", vars(n))),
            ("captured vars", &|n| {
                let uses = (0..n).map(|i| format!("x{i}")).collect::<Vec<_>>().join("; ");
                format!("function f() {{ {} return () => {{ {uses}; }} }}", vars(n))
            }),
            ("a generator's vars", &|n| format!("function* f() {{ {} yield () => x0 + x{}; }}", vars(n), n - 1)),
            ("nested functions", &|n| format!("function f(i) {{ {} }}", fns(n))),
            ("top-level functions", &|n| format!("var i; {}", fns(n))),
            ("top-level lets", &|n| lets(n)),
        ];
        for (what, source) in shapes {
            let scans = |n| {
                let before = SCANS.with(|c| c.get());
                crate::js::compile(&source(n)).unwrap_or_else(|e| panic!("{what}: {e}"));
                SCANS.with(|c| c.get()) - before
            };
            let (few, many) = (scans(500), scans(4000));
            assert!(many <= 9 * few + 1000, "{what}: {few} names looked at for 500, {many} for 4000");
        }
    }
}
