//! The importer needs maps, sequences and scalars only. Consume pull events so unsafe
//! constructs are rejected before an alias could expand or a deep tree could be built.

use saphyr_parser::{Event, Parser, ScalarStyle, ScanError, Span};
use serde_json::{Map, Value};

const MAX_DEPTH: usize = 48;

pub(super) fn parse(text: &str) -> Result<Value, String> {
    let mut events = Parser::new_from_str(text);
    if event(&mut events)? != Event::StreamStart
        || !matches!(event(&mut events)?, Event::DocumentStart(_))
    {
        return Err("expected a YAML document".into());
    }
    let first = event(&mut events)?;
    let value = read(&mut events, first, 0)?;
    if event(&mut events)? != Event::DocumentEnd || event(&mut events)? != Event::StreamEnd {
        return Err("expected exactly one YAML document".into());
    }
    Ok(value)
}

fn event<'a>(
    events: &mut impl Iterator<Item = Result<(Event<'a>, Span), ScanError>>,
) -> Result<Event<'a>, String> {
    let (event, _) = events
        .next()
        .ok_or("incomplete YAML document")?
        .map_err(|e| format!("invalid YAML: {}", e.to_string().escape_debug()))?;
    match event {
        Event::Alias(_) => Err("YAML aliases are unsupported".into()),
        Event::Scalar(_, _, _, Some(_))
        | Event::SequenceStart(_, Some(_))
        | Event::MappingStart(_, Some(_)) => Err("explicit YAML tags are unsupported".into()),
        Event::Scalar(_, _, 1.., _)
        | Event::SequenceStart(1.., _)
        | Event::MappingStart(1.., _) => Err("YAML anchors are unsupported".into()),
        _ => Ok(event),
    }
}

fn read<'a>(
    events: &mut impl Iterator<Item = Result<(Event<'a>, Span), ScanError>>,
    first: Event<'a>,
    depth: usize,
) -> Result<Value, String> {
    if depth >= MAX_DEPTH {
        return Err("YAML nesting limit exceeded".into());
    }
    match first {
        // Resolve only null. In particular GitHub's `on` key is an ordinary scalar.
        Event::Scalar(text, ScalarStyle::Plain, _, _)
            if matches!(text.as_ref(), "" | "~" | "null" | "Null" | "NULL") =>
        {
            Ok(Value::Null)
        }
        Event::Scalar(text, _, _, _) => Ok(Value::String(text.into_owned())),
        Event::SequenceStart(..) => {
            let mut values = Vec::new();
            loop {
                let start = event(events)?;
                if start == Event::SequenceEnd {
                    return Ok(Value::Array(values));
                }
                values.push(read(events, start, depth + 1)?);
            }
        }
        Event::MappingStart(..) => {
            let mut values = Map::new();
            loop {
                let key = match event(events)? {
                    Event::MappingEnd => return Ok(Value::Object(values)),
                    Event::Scalar(key, ..) if key != "<<" => key,
                    _ => return Err("unsupported YAML mapping key".into()),
                };
                if values.contains_key(key.as_ref()) {
                    return Err(format!("duplicate YAML mapping key {:?}", key));
                }
                let start = event(events)?;
                values.insert(key.into_owned(), read(events, start, depth + 1)?);
            }
        }
        _ => Err("expected a YAML scalar, map or sequence".into()),
    }
}
