//! Neutral requested-layout admission, with the original caller failure intact.
//! No runtime, Source, permissions, global allocator, thread local or unsafe code.
use crate::error::QueryError;
use std::alloc::Layout;
use std::collections::TryReserveError;
use std::fmt;
use std::ops::{Deref, DerefMut};

pub trait ParseAdmission {
    type Error;
    fn check_on(&self) -> Result<(), Self::Error>;
    fn reserve_layout_on(&self, requested: Layout) -> Result<(), Self::Error>;
}
pub enum ParseFailure<E> {
    Admission(E),
    Allocation(TryReserveError),
    LayoutOverflow,
    Syntax(QueryError),
}
impl<E: fmt::Debug> fmt::Debug for ParseFailure<E> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Admission(e) => f.debug_tuple("Admission").field(e).finish(),
            Self::Allocation(e) => f.debug_tuple("Allocation").field(e).finish(),
            Self::LayoutOverflow => f.write_str("LayoutOverflow"),
            Self::Syntax(e) => f.debug_tuple("Syntax").field(e).finish(),
        }
    }
}
pub type ParseResult<T, A> = Result<T, ParseFailure<<A as ParseAdmission>::Error>>;
pub fn check_on<A: ParseAdmission>(a: &A) -> ParseResult<(), A> {
    a.check_on().map_err(ParseFailure::Admission)
}
/// Charge the whole new requested allocation, not only incremental occupied
/// elements. Old allocation charges are not refunded on growth or drop.
pub fn reserve_vec_on<A: ParseAdmission, T>(
    a: &A,
    values: &mut Vec<T>,
    additional: usize,
) -> ParseResult<(), A> {
    check_on(a)?;
    let target = values
        .len()
        .checked_add(additional)
        .ok_or(ParseFailure::LayoutOverflow)?;
    if target <= values.capacity() {
        return Ok(());
    }
    let layout = Layout::array::<T>(target).map_err(|_| ParseFailure::LayoutOverflow)?;
    a.reserve_layout_on(layout)
        .map_err(ParseFailure::Admission)?;
    values
        .try_reserve_exact(additional)
        .map_err(ParseFailure::Allocation)?;
    check_on(a)
}
pub fn push_on<A: ParseAdmission, T>(a: &A, values: &mut Vec<T>, value: T) -> ParseResult<(), A> {
    reserve_vec_on(a, values, 1)?;
    values.push(value);
    Ok(())
}
pub fn reserve_string_on<A: ParseAdmission>(
    a: &A,
    text: &mut String,
    additional: usize,
) -> ParseResult<(), A> {
    check_on(a)?;
    let target = text
        .len()
        .checked_add(additional)
        .ok_or(ParseFailure::LayoutOverflow)?;
    if target <= text.capacity() {
        return Ok(());
    }
    let layout = Layout::array::<u8>(target).map_err(|_| ParseFailure::LayoutOverflow)?;
    a.reserve_layout_on(layout)
        .map_err(ParseFailure::Admission)?;
    text.try_reserve_exact(additional)
        .map_err(ParseFailure::Allocation)?;
    check_on(a)
}
pub fn text_on<A: ParseAdmission>(a: &A, text: &str) -> ParseResult<String, A> {
    let mut owned = String::new();
    reserve_string_on(a, &mut owned, text.len())?;
    owned.push_str(text);
    Ok(owned)
}
pub fn push_str_on<A: ParseAdmission>(a: &A, text: &mut String, tail: &str) -> ParseResult<(), A> {
    reserve_string_on(a, text, tail.len())?;
    text.push_str(tail);
    Ok(())
}
pub fn push_char_on<A: ParseAdmission>(a: &A, text: &mut String, c: char) -> ParseResult<(), A> {
    reserve_string_on(a, text, c.len_utf8())?;
    text.push(c);
    Ok(())
}
struct CountFmt<'a, A: ParseAdmission> {
    admission: &'a A,
    bytes: usize,
    cause: Option<ParseFailure<A::Error>>,
}
impl<A: ParseAdmission> fmt::Write for CountFmt<'_, A> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if let Err(cause) = check_on(self.admission) {
            self.cause = Some(cause);
            return Err(fmt::Error);
        }
        match self.bytes.checked_add(s.len()) {
            Some(n) => {
                self.bytes = n;
                Ok(())
            }
            None => {
                self.cause = Some(ParseFailure::LayoutOverflow);
                Err(fmt::Error)
            }
        }
    }
}
struct FixedFmt<'a, A: ParseAdmission> {
    admission: &'a A,
    text: &'a mut String,
    limit: usize,
    cause: Option<ParseFailure<A::Error>>,
}
impl<A: ParseAdmission> fmt::Write for FixedFmt<'_, A> {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        if let Err(cause) = check_on(self.admission) {
            self.cause = Some(cause);
            return Err(fmt::Error);
        }
        if self
            .text
            .len()
            .checked_add(s.len())
            .is_none_or(|n| n > self.limit)
        {
            self.cause = Some(ParseFailure::LayoutOverflow);
            return Err(fmt::Error);
        }
        // Full exact buffer was admitted before formatting begins.
        self.text.push_str(s);
        Ok(())
    }
}
pub fn format_on<A: ParseAdmission>(a: &A, args: fmt::Arguments<'_>) -> ParseResult<String, A> {
    let mut count = CountFmt {
        admission: a,
        bytes: 0,
        cause: None,
    };
    let result = fmt::write(&mut count, args);
    if let Some(cause) = count.cause {
        return Err(cause);
    }
    if result.is_err() {
        return Err(ParseFailure::LayoutOverflow);
    }
    let limit = count.bytes;
    let mut text = String::new();
    reserve_string_on(a, &mut text, limit)?;
    let mut writer = FixedFmt {
        admission: a,
        text: &mut text,
        limit,
        cause: None,
    };
    let result = fmt::write(&mut writer, args);
    if let Some(cause) = writer.cause {
        return Err(cause);
    }
    if result.is_err() || writer.text.len() != limit {
        return Err(ParseFailure::LayoutOverflow);
    }
    check_on(a)?;
    Ok(text)
}

/// One recursive node, owned by a fallible Vec allocation of the actual T
/// layout. No Box allocation/header estimate or into_boxed_slice reallocation.
#[derive(Debug, PartialEq)]
pub struct ParseBox<T> {
    cell: Vec<T>,
}
impl<T> ParseBox<T> {
    pub fn new_on<A: ParseAdmission>(a: &A, value: T) -> ParseResult<Self, A> {
        let mut cell = Vec::new();
        push_on(a, &mut cell, value)?;
        Ok(Self { cell })
    }
    pub fn into_inner(self) -> T {
        self.cell
            .into_iter()
            .next()
            .expect("private one-cell invariant")
    }
}
impl<T> Deref for ParseBox<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.cell[0]
    }
}
impl<T> DerefMut for ParseBox<T> {
    fn deref_mut(&mut self) -> &mut T {
        &mut self.cell[0]
    }
}

/// Linear storage preserves original logical map semantics without charging a
/// guessed std HashMap bucket/control-byte layout.
#[derive(Debug, PartialEq)]
pub struct ParseMap<K, V> {
    entries: Vec<(K, V)>,
}
impl<K: PartialEq, V> ParseMap<K, V> {
    pub fn new() -> Self {
        Self {
            entries: Vec::new(),
        }
    }
    pub fn get_on<A: ParseAdmission>(&self, a: &A, key: &K) -> ParseResult<Option<&V>, A> {
        for (k, v) in &self.entries {
            check_on(a)?;
            if k == key {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }
    pub fn insert_on<A: ParseAdmission>(
        &mut self,
        a: &A,
        key: K,
        value: V,
    ) -> ParseResult<Option<V>, A> {
        for (k, v) in &mut self.entries {
            check_on(a)?;
            if k == &key {
                return Ok(Some(std::mem::replace(v, value)));
            }
        }
        push_on(a, &mut self.entries, (key, value))?;
        Ok(None)
    }
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.entries.iter().map(|(k, v)| (k, v))
    }
}
impl<K, V> ParseMap<K, V> {
    pub fn lookup_on<A: ParseAdmission, Q: PartialEq + ?Sized>(
        &self,
        a: &A,
        key: &Q,
    ) -> ParseResult<Option<&V>, A>
    where
        K: std::borrow::Borrow<Q>,
    {
        for (k, v) in &self.entries {
            check_on(a)?;
            if k.borrow() == key {
                return Ok(Some(v));
            }
        }
        Ok(None)
    }
}
#[derive(Debug, PartialEq)]
pub struct ParseSet<T> {
    values: Vec<T>,
}
impl<T: PartialEq> Default for ParseSet<T> {
    fn default() -> Self {
        Self::new()
    }
}
impl<T: PartialEq> ParseSet<T> {
    pub fn new() -> Self {
        Self { values: Vec::new() }
    }
    pub fn insert_on<A: ParseAdmission>(&mut self, a: &A, value: T) -> ParseResult<bool, A> {
        for old in &self.values {
            check_on(a)?;
            if old == &value {
                return Ok(false);
            }
        }
        push_on(a, &mut self.values, value)?;
        Ok(true)
    }
    pub fn contains_on<A: ParseAdmission>(&self, a: &A, value: &T) -> ParseResult<bool, A> {
        for old in &self.values {
            check_on(a)?;
            if old == value {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
pub trait PushOn<T> {
    fn push_on<A: ParseAdmission>(&mut self, a: &A, value: T) -> ParseResult<(), A>;
}
impl<T> PushOn<T> for Vec<T> {
    fn push_on<A: ParseAdmission>(&mut self, a: &A, value: T) -> ParseResult<(), A> {
        push_on(a, self, value)
    }
}
impl PushOn<char> for String {
    fn push_on<A: ParseAdmission>(&mut self, a: &A, value: char) -> ParseResult<(), A> {
        push_char_on(a, self, value)
    }
}
pub trait DisplayCopyOn {
    fn display_copy_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A>;
}
impl<T: fmt::Display + ?Sized> DisplayCopyOn for T {
    fn display_copy_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A> {
        format_on(a, format_args!("{}", self))
    }
}
pub trait IntoTextOn {
    fn into_text_on<A: ParseAdmission>(self, a: &A) -> ParseResult<String, A>;
}
impl IntoTextOn for String {
    fn into_text_on<A: ParseAdmission>(self, a: &A) -> ParseResult<String, A> {
        check_on(a)?;
        Ok(self)
    }
}
impl IntoTextOn for &str {
    fn into_text_on<A: ParseAdmission>(self, a: &A) -> ParseResult<String, A> {
        text_on(a, self)
    }
}
pub trait StringPorts {
    fn push_str_on<A: ParseAdmission>(&mut self, a: &A, tail: &str) -> ParseResult<(), A>;
    fn ascii_upper_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A>;
    fn ascii_lower_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A>;
}
impl StringPorts for String {
    fn push_str_on<A: ParseAdmission>(&mut self, a: &A, tail: &str) -> ParseResult<(), A> {
        push_str_on(a, self, tail)
    }
    fn ascii_upper_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A> {
        ascii_case_on(a, self, true)
    }
    fn ascii_lower_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A> {
        ascii_case_on(a, self, false)
    }
}
pub trait StrCasePorts {
    fn ascii_upper_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A>;
    fn ascii_lower_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A>;
}
impl StrCasePorts for str {
    fn ascii_upper_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A> {
        ascii_case_on(a, self, true)
    }
    fn ascii_lower_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<String, A> {
        ascii_case_on(a, self, false)
    }
}
pub trait VecPorts<T> {
    fn extend_on<A: ParseAdmission>(
        &mut self,
        a: &A,
        values: impl IntoIterator<Item = T>,
    ) -> ParseResult<(), A>;
}
impl<T> VecPorts<T> for Vec<T> {
    fn extend_on<A: ParseAdmission>(
        &mut self,
        a: &A,
        values: impl IntoIterator<Item = T>,
    ) -> ParseResult<(), A> {
        extend_on(a, self, values)
    }
}
pub fn collect_results_on<A: ParseAdmission, T>(
    a: &A,
    values: impl IntoIterator<Item = ParseResult<T, A>>,
) -> ParseResult<Vec<T>, A> {
    let mut out = Vec::new();
    for value in values {
        push_on(a, &mut out, value?)?;
    }
    Ok(out)
}
impl<T> ParseSet<T> {
    pub fn lookup_on<A: ParseAdmission, Q: PartialEq + ?Sized>(
        &self,
        a: &A,
        key: &Q,
    ) -> ParseResult<bool, A>
    where
        T: std::borrow::Borrow<Q>,
    {
        for old in &self.values {
            check_on(a)?;
            if old.borrow() == key {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
impl<K, V> ParseMap<K, V> {
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}
impl<K: PartialEq, V> Default for ParseMap<K, V> {
    fn default() -> Self {
        Self::new()
    }
}

pub trait CloneOn: Sized {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A>;
}
impl CloneOn for String {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        text_on(a, self)
    }
}
impl<T: CloneOn> CloneOn for Vec<T> {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        let mut out = Vec::new();
        reserve_vec_on(a, &mut out, self.len())?;
        for value in self {
            check_on(a)?;
            out.push(value.clone_on(a)?);
        }
        Ok(out)
    }
}
impl<T: CloneOn> CloneOn for Option<T> {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        match self {
            Some(v) => Ok(Some(v.clone_on(a)?)),
            None => {
                check_on(a)?;
                Ok(None)
            }
        }
    }
}
impl<T: CloneOn> CloneOn for ParseBox<T> {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        Self::new_on(a, self.deref().clone_on(a)?)
    }
}
macro_rules! scalar_clone {($($t:ty),+)=>{$(impl CloneOn for $t{fn clone_on<A:ParseAdmission>(&self,a:&A)->ParseResult<Self,A>{check_on(a)?;Ok(*self)}})+}}
scalar_clone!(bool, usize, u64, i64, f64, rena_rdf::term::BaseDir);
impl<T: CloneOn, U: CloneOn> CloneOn for (T, U) {
    fn clone_on<A: ParseAdmission>(&self, a: &A) -> ParseResult<Self, A> {
        Ok((self.0.clone_on(a)?, self.1.clone_on(a)?))
    }
}
pub fn collect_on<A: ParseAdmission, T>(
    a: &A,
    values: impl IntoIterator<Item = T>,
) -> ParseResult<Vec<T>, A> {
    let mut out = Vec::new();
    for value in values {
        push_on(a, &mut out, value)?;
    }
    Ok(out)
}
pub fn extend_on<A: ParseAdmission, T>(
    a: &A,
    out: &mut Vec<T>,
    values: impl IntoIterator<Item = T>,
) -> ParseResult<(), A> {
    for value in values {
        push_on(a, out, value)?;
    }
    Ok(())
}
pub fn join_on<A: ParseAdmission>(
    a: &A,
    parts: &[&str],
    separator: &str,
) -> ParseResult<String, A> {
    let mut length = 0usize;
    for (index, part) in parts.iter().enumerate() {
        check_on(a)?;
        length = length
            .checked_add(part.len())
            .ok_or(ParseFailure::LayoutOverflow)?;
        if index > 0 {
            length = length
                .checked_add(separator.len())
                .ok_or(ParseFailure::LayoutOverflow)?;
        }
    }
    let mut out = String::new();
    reserve_string_on(a, &mut out, length)?;
    for (index, part) in parts.iter().enumerate() {
        check_on(a)?;
        if index > 0 {
            out.push_str(separator);
        }
        out.push_str(part);
    }
    Ok(out)
}
pub fn ascii_case_on<A: ParseAdmission>(a: &A, text: &str, upper: bool) -> ParseResult<String, A> {
    let mut out = String::new();
    reserve_string_on(a, &mut out, text.len())?;
    for c in text.chars() {
        check_on(a)?;
        out.push(if upper {
            c.to_ascii_uppercase()
        } else {
            c.to_ascii_lowercase()
        });
    }
    Ok(out)
}
pub fn parse_error_on<A: ParseAdmission>(
    a: &A,
    args: fmt::Arguments<'_>,
) -> ParseFailure<A::Error> {
    match format_on(a, args) {
        Ok(text) => ParseFailure::Syntax(QueryError::Parse(text)),
        Err(original) => original,
    }
}
pub fn unsupported_error_on<A: ParseAdmission>(
    a: &A,
    args: fmt::Arguments<'_>,
) -> ParseFailure<A::Error> {
    match format_on(a, args) {
        Ok(text) => ParseFailure::Syntax(QueryError::Unsupported(text)),
        Err(original) => original,
    }
}
