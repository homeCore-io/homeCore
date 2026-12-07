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
//! [`LogLine::redacted`]: hc_types::LogLine::redacted

use hc_types::log_line::{is_secret_name, redact_text, REDACTED};
use std::fmt;
use tracing::field::{display, DisplayValue, Field, Value, Visit};
use tracing::{Event, Subscriber};
use tracing_subscriber::fmt::format::{FormatEvent, FormatFields, Writer};
use tracing_subscriber::fmt::FmtContext;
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
        let values: Vec<(&Field, Option<&dyn Value>)> = seen
            .fields
            .iter()
            .map(|(f, v)| (f, Some(v.as_value())))
            .collect();
        with_event(event, &values, |masked| {
            self.0.format_event(ctx, writer, masked)
        })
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

/// Call `f` with a copy of `event` carrying `values` instead of its own.
///
/// A `ValueSet` is built from a fixed-size array, so the length is matched
/// here; tracing allows at most 32 fields on a callsite.
fn with_event<R>(
    event: &Event<'_>,
    values: &[(&Field, Option<&dyn Value>)],
    f: impl FnOnce(&Event<'_>) -> R,
) -> R {
    macro_rules! by_len {
        ($($n:literal)*) => {
            match values.len() {
                $($n => {
                    let arr: &[(&Field, Option<&dyn Value>); $n] =
                        values.try_into().expect("length matched");
                    let set = event.metadata().fields().value_set(arr);
                    let copy = if event.is_root() {
                        Event::new_child_of(None, event.metadata(), &set)
                    } else if let Some(parent) = event.parent() {
                        Event::new_child_of(parent.clone(), event.metadata(), &set)
                    } else {
                        Event::new(event.metadata(), &set)
                    };
                    f(&copy)
                })*
                // More fields than a callsite can declare: not reachable.
                _ => f(event),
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
