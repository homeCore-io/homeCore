//! Secrets masked in the formatted outputs (stderr and the log files), by the
//! rule the live stream and the warn file already use: [`LogLine::redacted`].
//!
//! The fmt formatters read an event's fields with their own visitors — the
//! JSON and pretty ones without going through a field formatter at all — so
//! the masking happens one step earlier. [`Redacting`] wraps any event
//! formatter: when an event carries a secret-named field, or a message or
//! string with `Bearer …` or `token=…` in it, the formatter is handed a copy
//! of the event with those values replaced; otherwise the event itself, so
//! the output is unchanged for every line with nothing to hide.
//!
//! A span's fields never pass through the event formatter: the fmt layer
//! formats them once, when they are recorded, with its field formatter, and
//! prints that text on every line inside the span. [`Masking`] wraps the
//! field formatter by the same rule, so `info_span!("login", password = %p)`
//! and `span.record("token", …)` are masked as they are stored.
//!
//! [`LogLine::redacted`]: hc_types::LogLine::redacted

use hc_types::log_line::{is_secret_name, redact_text, REDACTED};
use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use tracing::field::{display, DisplayValue, Field, FieldSet, Value, ValueSet, Visit};
use tracing::span::Record;
use tracing::{Event, Subscriber};
use tracing_subscriber::field::{RecordFields, VisitOutput};
use tracing_subscriber::fmt::format::{
    DefaultFields, FormatEvent, FormatFields, JsonFields, Pretty, PrettyVisitor, Writer,
};
use tracing_subscriber::fmt::{FmtContext, FormattedFields};
use tracing_subscriber::registry::LookupSpan;

/// An event formatter that masks secrets before `F` sees them.
pub(crate) struct Redacting<F>(pub(crate) F);

impl<S, N, F> FormatEvent<S, N> for Redacting<F>
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
    F: FormatEvent<S, N>,
{
    fn format_event(
        &self,
        ctx: &FmtContext<'_, S, N>,
        writer: Writer<'_>,
        event: &Event<'_>,
    ) -> fmt::Result {
        let mut seen = Captured::default();
        event.record(&mut seen);
        if !seen.changed {
            return self.0.format_event(ctx, writer, event);
        }
        let values = seen.values();
        with_value_set(event.metadata().fields(), &values, |set| {
            let copy = if event.is_root() {
                Event::new_child_of(None, event.metadata(), set)
            } else if let Some(parent) = event.parent() {
                Event::new_child_of(parent.clone(), event.metadata(), set)
            } else {
                Event::new(event.metadata(), set)
            };
            self.0.format_event(ctx, writer, &copy)
        })
    }
}

/// A field formatter that masks secrets before `N` sees them: the fields of
/// a span, as they are recorded, and (in the compact and full formats) an
/// event's, which [`Redacting`] has already masked, so they pass unchanged.
pub(crate) struct Masking<N>(pub(crate) N);

impl<N: Fields> Masking<N> {
    /// `fields`, masked, handed to `f`; `fields` itself when nothing is.
    fn masked<R: RecordFields>(
        fields: R,
        f: impl FnOnce(&dyn RecordFieldsDyn) -> fmt::Result,
    ) -> fmt::Result {
        let mut seen = Captured::default();
        fields.record(&mut seen);
        if !seen.changed {
            return f(&fields);
        }
        let values = seen.values();
        // Recording a `ValueSet` reads only its values and its callsite, so
        // a field set with no names, on the fields' own callsite, will do.
        let set = FieldSet::new(&[], seen.fields[0].0.callsite());
        with_value_set(&set, &values, |vs| f(&Record::new(vs)))
    }
}

/// `RecordFields` is sealed and generic; this lets a masked copy and the
/// original share one call.
pub(crate) trait RecordFieldsDyn {
    fn record_dyn(&self, visitor: &mut dyn Visit);
}

impl<R: RecordFields> RecordFieldsDyn for R {
    fn record_dyn(&self, visitor: &mut dyn Visit) {
        self.record(visitor);
    }
}

/// A [`RecordFieldsDyn`] as something a field formatter takes.
pub(crate) struct AsRecord<'a>(&'a dyn RecordFieldsDyn);

impl AsRecord<'_> {
    fn record(&self, visitor: &mut dyn Visit) {
        self.0.record_dyn(visitor);
    }
}

impl<'w, N: Fields> FormatFields<'w> for Masking<N> {
    fn format_fields<R: RecordFields>(&self, writer: Writer<'w>, fields: R) -> fmt::Result {
        Self::masked(fields, |r| self.0.format_into(writer, AsRecord(r)))
    }

    fn add_fields(
        &self,
        current: &'w mut FormattedFields<Self>,
        fields: &Record<'_>,
    ) -> fmt::Result {
        Self::masked(fields, |r| self.0.add_into(current, AsRecord(r)))
    }
}

/// The field formatters the fmt layers use, each formatting and adding to
/// a span's fields as it does on its own. `FormattedFields` is keyed by the
/// formatter's type, so `add_fields` can't be handed on to the inner one.
pub(crate) trait Fields: for<'w> FormatFields<'w> + Sized {
    fn format_into(&self, writer: Writer<'_>, fields: AsRecord<'_>) -> fmt::Result;
    fn add_into(
        &self,
        current: &mut FormattedFields<Masking<Self>>,
        fields: AsRecord<'_>,
    ) -> fmt::Result;
}

/// The visitor each formatter records with, run over [`AsRecord`].
macro_rules! visit {
    ($visitor:expr, $fields:expr) => {{
        let mut v = $visitor;
        $fields.record(&mut v);
        v.finish()
    }};
}

impl Fields for DefaultFields {
    fn format_into(&self, writer: Writer<'_>, fields: AsRecord<'_>) -> fmt::Result {
        use tracing_subscriber::field::MakeVisitor;
        visit!(self.make_visitor(writer), fields)
    }
    fn add_into(
        &self,
        current: &mut FormattedFields<Masking<Self>>,
        fields: AsRecord<'_>,
    ) -> fmt::Result {
        // As `FormatFields::add_fields` does by default.
        if !current.fields.is_empty() {
            current.fields.push(' ');
        }
        self.format_into(current.as_writer(), fields)
    }
}

impl Fields for Pretty {
    fn format_into(&self, writer: Writer<'_>, fields: AsRecord<'_>) -> fmt::Result {
        visit!(PrettyVisitor::new(writer, true), fields)
    }
    fn add_into(
        &self,
        current: &mut FormattedFields<Masking<Self>>,
        fields: AsRecord<'_>,
    ) -> fmt::Result {
        let empty = current.is_empty();
        visit!(PrettyVisitor::new(current.as_writer(), empty), fields)
    }
}

impl Fields for JsonFields {
    fn format_into(&self, mut writer: Writer<'_>, fields: AsRecord<'_>) -> fmt::Result {
        visit!(
            tracing_subscriber::fmt::format::JsonVisitor::new(&mut writer),
            fields
        )
    }
    fn add_into(
        &self,
        current: &mut FormattedFields<Masking<Self>>,
        fields: AsRecord<'_>,
    ) -> fmt::Result {
        if current.is_empty() {
            return self.format_into(current.as_writer(), fields);
        }
        // As `JsonFields::add_fields` does: the new fields merged into the
        // object already stored, so it stays one valid JSON object.
        let mut added = String::new();
        self.format_into(Writer::new(&mut added), fields)?;
        let mut map: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(current).map_err(|_| fmt::Error)?;
        let added: BTreeMap<String, serde_json::Value> =
            serde_json::from_str(&added).map_err(|_| fmt::Error)?;
        map.extend(added);
        current.fields = serde_json::to_string(&map).map_err(|_| fmt::Error)?;
        Ok(())
    }
}

/// One field's value, owned, as it will be handed on.
enum Owned {
    Str(String),
    Shown(DisplayValue<String>),
    I64(i64),
    U64(u64),
    I128(i128),
    U128(u128),
    F64(f64),
    Bool(bool),
    Err(Box<dyn Error + Send + Sync>),
}

impl Owned {
    fn as_value(&self) -> &dyn Value {
        match self {
            Owned::Str(v) => v,
            Owned::Shown(v) => v,
            Owned::I64(v) => v,
            Owned::U64(v) => v,
            Owned::I128(v) => v,
            Owned::U128(v) => v,
            Owned::F64(v) => v,
            Owned::Bool(v) => v,
            Owned::Err(v) => v,
        }
    }
}

/// Every field of an event, with secrets masked, and whether any was.
#[derive(Default)]
struct Captured {
    fields: Vec<(Field, Owned)>,
    changed: bool,
}

impl Captured {
    fn values(&self) -> Vec<(&Field, Option<&dyn Value>)> {
        self.fields
            .iter()
            .map(|(f, v)| (f, Some(v.as_value())))
            .collect()
    }

    /// A secret-named field, whatever its type, reads as [`REDACTED`].
    fn secret(&mut self, field: &Field) -> bool {
        if field.name() != "message" && is_secret_name(field.name()) {
            self.fields
                .push((field.clone(), Owned::Str(REDACTED.into())));
            self.changed = true;
            return true;
        }
        false
    }

    fn scalar(&mut self, field: &Field, v: Owned) {
        if !self.secret(field) {
            self.fields.push((field.clone(), v));
        }
    }
}

impl Visit for Captured {
    fn record_str(&mut self, field: &Field, value: &str) {
        if self.secret(field) {
            return;
        }
        let clean = redact_text(value);
        self.changed |= clean != value;
        self.fields.push((field.clone(), Owned::Str(clean)));
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if self.secret(field) {
            return;
        }
        let shown = format!("{value:?}");
        let clean = redact_text(&shown);
        self.changed |= clean != shown;
        // Shown with `Display`, the text reads exactly as the `Debug` did.
        self.fields
            .push((field.clone(), Owned::Shown(display(clean))));
    }

    /// An error keeps its chain of sources, which the compact, full and
    /// pretty formats print, with its own text and each source's masked.
    fn record_error(&mut self, field: &Field, value: &(dyn Error + 'static)) {
        if self.secret(field) {
            return;
        }
        let (masked, changed) = MaskedError::of(value);
        self.changed |= changed;
        self.fields
            .push((field.clone(), Owned::Err(Box::new(masked))));
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.scalar(field, Owned::I64(value));
    }
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.scalar(field, Owned::U64(value));
    }
    fn record_i128(&mut self, field: &Field, value: i128) {
        self.scalar(field, Owned::I128(value));
    }
    fn record_u128(&mut self, field: &Field, value: u128) {
        self.scalar(field, Owned::U128(value));
    }
    fn record_f64(&mut self, field: &Field, value: f64) {
        self.scalar(field, Owned::F64(value));
    }
    fn record_bool(&mut self, field: &Field, value: bool) {
        self.scalar(field, Owned::Bool(value));
    }
}

/// An error as it will be shown: its text, its `Debug` (what the JSON
/// format prints) and its sources, each masked.
struct MaskedError {
    shown: String,
    debug: String,
    source: Option<Box<MaskedError>>,
}

impl MaskedError {
    /// `err` masked, and whether anything in it was.
    fn of(err: &(dyn Error + 'static)) -> (Self, bool) {
        let shown = err.to_string();
        let debug = format!("{err:?}");
        let (source, mut changed) = match err.source() {
            Some(s) => {
                let (s, c) = Self::of(s);
                (Some(Box::new(s)), c)
            }
            None => (None, false),
        };
        let (shown_clean, debug_clean) = (redact_text(&shown), redact_text(&debug));
        changed |= shown_clean != shown || debug_clean != debug;
        let masked = Self {
            shown: shown_clean,
            debug: debug_clean,
            source,
        };
        (masked, changed)
    }
}

impl fmt::Display for MaskedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.shown)
    }
}

impl fmt::Debug for MaskedError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.debug)
    }
}

impl Error for MaskedError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        self.source.as_deref().map(|s| s as _)
    }
}

/// Call `f` with `values` as a `ValueSet` of `fields`.
///
/// A `ValueSet` is built from a fixed-size array, so the length is matched
/// here; tracing allows at most 32 fields on a callsite.
fn with_value_set<R>(
    fields: &FieldSet,
    values: &[(&Field, Option<&dyn Value>)],
    f: impl FnOnce(&ValueSet<'_>) -> R,
) -> R {
    macro_rules! by_len {
        ($($n:literal)*) => {
            match values.len() {
                $($n => {
                    let arr: &[(&Field, Option<&dyn Value>); $n] =
                        values.try_into().expect("length matched");
                    f(&fields.value_set(arr))
                })*
                // More fields than a callsite can declare: not reachable.
                // Should it be, the fields are left out rather than shown.
                _ => f(&fields.value_set(&[])),
            }
        };
    }
    by_len!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25 26 27 28 29 30 31 32)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::io::Write;
    use std::sync::{Arc, Mutex};

    /// A writer the tests can read back.
    #[derive(Clone, Default)]
    pub(crate) struct Buf(pub(crate) Arc<Mutex<Vec<u8>>>);

    impl Buf {
        pub(crate) fn text(&self) -> String {
            String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
        }
    }

    impl Write for Buf {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(b);
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Buf {
        type Writer = Buf;
        fn make_writer(&'a self) -> Buf {
            self.clone()
        }
    }

    /// The two lines every output is checked with, and what must not appear.
    pub(crate) fn log_two_secrets() {
        tracing::info!(password = "hunter2", user = "ann", "signing in");
        tracing::warn!("sent Authorization: Bearer abc123 upstream");
    }

    pub(crate) fn assert_masked(out: &str) {
        assert!(!out.contains("hunter2"), "password leaked: {out}");
        assert!(!out.contains("abc123"), "bearer token leaked: {out}");
        assert!(out.contains("<redacted>"), "nothing marked redacted: {out}");
        assert!(out.contains("ann"), "an ordinary field went missing: {out}");
        assert!(
            out.contains("signing in"),
            "the message went missing: {out}"
        );
    }
}
