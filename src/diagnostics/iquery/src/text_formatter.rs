// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use diagnostics_data::{InspectData, InspectHandleName, InspectMetadata};
use diagnostics_hierarchy::{
    ArrayContent, DiagnosticsHierarchy, ExponentialHistogram, LinearHistogram, Property,
};
use either::Either;
use nom::HexDisplay;
use num_traits::{Bounded, Zero};
use safe_string::TermSafe;
use std::fmt;
use std::ops::{Add, AddAssign, Mul, MulAssign};

const INDENT: usize = 2;
const HEX_DISPLAY_CHUNK_SIZE: usize = 16;

pub fn format<W>(w: &mut W, path: &str, diagnostics_hierarchy: DiagnosticsHierarchy) -> fmt::Result
where
    W: fmt::Write,
{
    writeln!(w, "{}:", TermSafe::from_str_escaped(path))?;
    output_hierarchy(w, &diagnostics_hierarchy, 1)
}

pub fn output_schema<W>(w: &mut W, schema: &InspectData) -> fmt::Result
where
    W: fmt::Write,
{
    let InspectData {
        moniker,
        metadata: InspectMetadata { errors, name, component_url, timestamp, escrowed },
        payload,
        data_source: _,
        version: _,
    } = schema;

    writeln!(w, "{}:", TermSafe::from_str_escaped(moniker))?;
    writeln!(w, "  metadata:")?;
    if let Some(errors) = &errors {
        let errors = errors.join(", ");
        writeln!(w, "    errors = {}", TermSafe::from_str_escaped(&errors))?;
    }

    match &name {
        InspectHandleName::Filename(f) => {
            writeln!(w, "    filename = {}", TermSafe::from_str_escaped(f))?;
        }
        InspectHandleName::Name(n) => {
            writeln!(w, "    name = {}", TermSafe::from_str_escaped(n))?;
        }
    }

    writeln!(w, "    component_url = {}", TermSafe::from_str_escaped(component_url))?;
    writeln!(w, "    timestamp = {}", timestamp.into_nanos())?;

    if *escrowed {
        writeln!(w, "    escrowed = true")?;
    }

    match &payload {
        Some(hierarchy) => {
            writeln!(w, "  payload:")?;
            output_hierarchy(w, hierarchy, 2)
        }
        None => writeln!(w, "  payload: null"),
    }
}

fn output_hierarchy<W>(
    w: &mut W,
    diagnostics_hierarchy: &DiagnosticsHierarchy,
    indent: usize,
) -> fmt::Result
where
    W: fmt::Write,
{
    let name_indent = " ".repeat(INDENT * indent);
    let value_indent = " ".repeat(INDENT * (indent + 1));
    let array_broken_line_indent = " ".repeat(INDENT * (indent + 2));

    writeln!(w, "{}{}:", name_indent, TermSafe::from_str_escaped(&diagnostics_hierarchy.name))?;

    for property in &diagnostics_hierarchy.properties {
        match property {
            Property::String(name, value) => writeln!(
                w,
                "{value_indent}{} = {}",
                TermSafe::from_str_escaped(name),
                TermSafe::from_str_escaped(value)
            )?,
            Property::Int(name, value) => {
                writeln!(w, "{value_indent}{} = {value}", TermSafe::from_str_escaped(name))?
            }
            Property::Uint(name, value) => {
                writeln!(w, "{value_indent}{} = {value}", TermSafe::from_str_escaped(name))?
            }
            Property::Double(name, value) => {
                writeln!(w, "{value_indent}{} = {value:.6}", TermSafe::from_str_escaped(name))?
            }
            Property::Bytes(name, array) => {
                let byte_str: String = array
                    .to_hex(HEX_DISPLAY_CHUNK_SIZE)
                    .chars()
                    .map(|c| {
                        if safe_string::is_control_character(c) && c != '\n' && c != '\t' {
                            '.'
                        } else {
                            c
                        }
                    })
                    .collect();
                writeln!(
                    w,
                    "{}{} = Binary:\n{}",
                    value_indent,
                    TermSafe::from_str_escaped(name),
                    byte_str.trim()
                )?;
            }
            Property::Bool(name, value) => {
                writeln!(w, "{value_indent}{} = {value}", TermSafe::from_str_escaped(name))?
            }
            Property::IntArray(name, array) => output_array(w, &value_indent, name, array)?,
            Property::UintArray(name, array) => output_array(w, &value_indent, name, array)?,
            Property::DoubleArray(name, array) => output_array(w, &value_indent, name, array)?,
            Property::StringList(name, list) => {
                let safe_name = TermSafe::from_str_escaped(name);
                let max_line_length = 100;
                let length_of_brackets = 2;
                let length_of_comma_space = 2;
                let total_len = list
                    .iter()
                    .fold(length_of_brackets, |acc, v| acc + v.len() + length_of_comma_space);
                if total_len < max_line_length {
                    writeln!(w, "{value_indent}{safe_name} = {list:?}")?;
                } else {
                    writeln!(w, "{value_indent}{safe_name} = [")?;
                    for v in list {
                        writeln!(
                            w,
                            r#"{array_broken_line_indent}"{}","#,
                            TermSafe::from_str_escaped(v)
                        )?;
                    }
                    writeln!(w, "{value_indent}]")?;
                }
            }
        }
    }

    for child in &diagnostics_hierarchy.children {
        output_hierarchy(w, child, indent + 1)?;
    }
    Ok(())
}

trait FromUsize {
    fn from_usize(n: usize) -> Self;
}

impl FromUsize for i64 {
    fn from_usize(n: usize) -> Self {
        i64::try_from(n).unwrap()
    }
}

impl FromUsize for u64 {
    fn from_usize(n: usize) -> Self {
        u64::try_from(n).unwrap()
    }
}

impl FromUsize for f64 {
    fn from_usize(n: usize) -> Self {
        u64::try_from(n).unwrap() as f64
    }
}

trait ExponentialBucketBound {
    fn bound(floor: Self, initial_step: Self, step_multiplier: Self, index: usize) -> Self;
}

impl ExponentialBucketBound for i64 {
    fn bound(floor: Self, initial_step: Self, step_multiplier: Self, index: usize) -> Self {
        floor + initial_step * i64::pow(step_multiplier, index as u32)
    }
}

impl ExponentialBucketBound for u64 {
    fn bound(floor: Self, initial_step: Self, step_multiplier: Self, index: usize) -> Self {
        floor + initial_step * u64::pow(step_multiplier, index as u32)
    }
}

impl ExponentialBucketBound for f64 {
    fn bound(floor: Self, initial_step: Self, step_multiplier: Self, index: usize) -> Self {
        floor + initial_step * f64::powi(step_multiplier, (index as u64) as i32)
    }
}

struct ExponentialBucketBoundsArgs<T> {
    floor: T,
    initial_step: T,
    step_multiplier: T,
    index: usize,
    size: usize,
}

fn exponential_bucket_bounds<T>(args: ExponentialBucketBoundsArgs<T>) -> (T, T)
where
    T: Bounded + Add<Output = T> + ExponentialBucketBound + Copy,
{
    let ExponentialBucketBoundsArgs { floor, initial_step, step_multiplier, index, size } = args;
    match index {
        0 => (T::min_value(), floor),
        1 if size == 2 => (floor, T::max_value()),
        1 => (floor, floor + initial_step),
        index if index == size - 1 => {
            (T::bound(floor, initial_step, step_multiplier, index - 2), T::max_value())
        }
        _ => (
            T::bound(floor, initial_step, step_multiplier, index - 2),
            T::bound(floor, initial_step, step_multiplier, index - 1),
        ),
    }
}

struct LinearBucketBoundsArgs<T> {
    floor: T,
    step: T,
    index: usize,
    size: usize,
}

fn linear_bucket_bounds<T>(args: LinearBucketBoundsArgs<T>) -> (T, T)
where
    T: Bounded + Add<Output = T> + Mul<Output = T> + FromUsize + Copy,
{
    let LinearBucketBoundsArgs { floor, step, index, size } = args;
    match index {
        0 => (T::min_value(), floor),
        index if index == size - 1 => (floor + step * T::from_usize(index - 1), T::max_value()),
        _ => (floor + step * T::from_usize(index - 1), floor + step * T::from_usize(index)),
    }
}

struct OutputHistogramArgs<'a, T, F> {
    indent: &'a str,
    name: &'a str,
    histogram_type: &'a str,
    counts: &'a [T],
    indexes: Option<&'a [usize]>,
    size: usize,
    bound_calculator: F,
}

fn output_histogram<T, F, W>(w: &mut W, args: OutputHistogramArgs<'_, T, F>) -> fmt::Result
where
    W: fmt::Write,
    T: NumberFormat + fmt::Display + PartialOrd + Zero,
    F: Fn(usize) -> (T, T),
{
    let OutputHistogramArgs {
        indent,
        name,
        histogram_type,
        counts,
        indexes,
        size,
        bound_calculator,
    } = args;
    let value_indent = format!("{}{}", indent, " ".repeat(INDENT));
    let safe_name = TermSafe::from_str_escaped(name);
    write!(
        w,
        "{indent}{safe_name}:\n\
                {value_indent}type = {histogram_type}\n\
                {value_indent}size = {size}\n\
                {value_indent}buckets = ["
    )?;
    let mut nonzero_counts = match indexes {
        None => Either::Left(counts.iter().enumerate().filter(|(_, count)| **count > T::zero())),
        Some(indexes) => Either::Right(
            indexes
                .iter()
                .zip(counts)
                .filter(|(_, count)| **count > T::zero())
                .map(|(u, t)| (*u, t)),
        ),
    }
    .peekable();
    while let Some((index, count)) = nonzero_counts.next() {
        let (low_bound, high_bound) = bound_calculator(index);
        write!(w, "[{},{})={}", low_bound.format(), high_bound.format(), count)?;
        if nonzero_counts.peek().is_some() {
            write!(w, ", ")?;
        }
    }
    writeln!(w, "]")
}

fn output_array<T, W>(
    w: &mut W,
    value_indent: &str,
    name: &str,
    array: &ArrayContent<T>,
) -> fmt::Result
where
    W: fmt::Write,
    T: AddAssign
        + MulAssign
        + Copy
        + Add<Output = T>
        + fmt::Display
        + NumberFormat
        + Bounded
        + Mul<Output = T>
        + ExponentialBucketBound
        + FromUsize
        + PartialOrd
        + Zero,
{
    let safe_name = TermSafe::from_str_escaped(name);
    match array {
        ArrayContent::Values(values) => {
            write!(w, "{value_indent}{safe_name} = [")?;
            for (i, value) in values.iter().enumerate() {
                write!(w, "{value}")?;
                if i < values.len() - 1 {
                    w.write_str(", ")?;
                }
            }
            writeln!(w, "]")
        }
        ArrayContent::LinearHistogram(LinearHistogram { floor, step, counts, indexes, size }) => {
            let bucket_bounder = |index| {
                linear_bucket_bounds::<T>(LinearBucketBoundsArgs {
                    floor: *floor,
                    step: *step,
                    index,
                    size: *size,
                })
            };
            output_histogram(
                w,
                OutputHistogramArgs {
                    indent: value_indent,
                    name: &safe_name,
                    histogram_type: "linear",
                    counts,
                    indexes: indexes.as_deref(),
                    size: *size,
                    bound_calculator: bucket_bounder,
                },
            )
        }
        ArrayContent::ExponentialHistogram(ExponentialHistogram {
            floor,
            initial_step,
            step_multiplier,
            counts,
            indexes,
            size,
        }) => {
            let bucket_bounder = |index| {
                exponential_bucket_bounds::<T>(ExponentialBucketBoundsArgs {
                    floor: *floor,
                    initial_step: *initial_step,
                    step_multiplier: *step_multiplier,
                    index,
                    size: *size,
                })
            };
            output_histogram(
                w,
                OutputHistogramArgs {
                    indent: value_indent,
                    name: &safe_name,
                    histogram_type: "exponential",
                    counts,
                    indexes: indexes.as_deref(),
                    size: *size,
                    bound_calculator: bucket_bounder,
                },
            )
        }
    }
}

trait NumberFormat {
    fn format(&self) -> String;
}

impl NumberFormat for i64 {
    fn format(&self) -> String {
        match *self {
            i64::MAX => "<max>".to_string(),
            i64::MIN => "<min>".to_string(),
            x => format!("{x}"),
        }
    }
}

impl NumberFormat for u64 {
    fn format(&self) -> String {
        match *self {
            u64::MAX => "<max>".to_string(),
            x => format!("{x}"),
        }
    }
}

impl NumberFormat for usize {
    fn format(&self) -> String {
        match *self {
            usize::MAX => "<max>".to_string(),
            x => format!("{x}"),
        }
    }
}

impl NumberFormat for f64 {
    fn format(&self) -> String {
        if *self == f64::MAX || *self == f64::INFINITY {
            "inf".to_string()
        } else if *self == f64::MIN || *self == f64::NEG_INFINITY {
            "-inf".to_string()
        } else {
            format!("{self}")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use diagnostics_data::{InspectDataBuilder, Timestamp};
    use test_case::test_case;

    #[fuchsia::test]
    fn test_array_line_breaks() {
        let h = DiagnosticsHierarchy {
            name: "test".into(),
            properties: vec![Property::StringList(
                "short_array".to_owned(),
                vec!["short".into(), "array".into()],
            )],
            children: vec![],
            missing: vec![],
        };
        let mut buf = String::new();
        output_hierarchy(&mut buf, &h, 2).unwrap();

        let expected = r#"    test:
      short_array = ["short", "array"]
"#;
        assert_eq!(expected, buf);

        // joined up would be 104 characters
        let long_array = vec![
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
            "12345678".into(),
        ];

        let h = DiagnosticsHierarchy {
            name: "test".into(),
            properties: vec![Property::StringList("long_array".to_owned(), long_array)],
            children: vec![],
            missing: vec![],
        };
        let mut buf = String::new();
        output_hierarchy(&mut buf, &h, 2).unwrap();

        let expected = r#"    test:
      long_array = [
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
        "12345678",
      ]
"#;
        assert_eq!(expected, buf);
    }

    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 0, size: 4 }, (i64::MIN, -10))]
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 1, size: 4 }, (-10, -8))]
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 2, size: 4 }, (-8, -6))]
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 3, size: 4 }, (-6, i64::MAX))]
    #[fuchsia::test(add_test_attr = false)]
    fn test_linear_bucket_bounds_i64(args: LinearBucketBoundsArgs<i64>, bounds: (i64, i64)) {
        // floor, step, index, size
        assert_eq!(linear_bucket_bounds(args), bounds);
    }

    // u64 min is 0, so the underflow bucket may be weird
    #[test_case(LinearBucketBoundsArgs { floor: 0, step: 2, index: 0, size: 4 }, (0, 0))]
    #[test_case(LinearBucketBoundsArgs { floor: 0, step: 2, index: 1, size: 4 }, (0, 2))]
    #[test_case(LinearBucketBoundsArgs { floor: 0, step: 2, index: 2, size: 4 }, (2, 4))]
    #[test_case(LinearBucketBoundsArgs { floor: 0, step: 2, index: 3, size: 4 }, (4, u64::MAX))]
    #[test_case(LinearBucketBoundsArgs { floor: 1, step: 2, index: 0, size: 4 }, (0, 1))]
    #[test_case(LinearBucketBoundsArgs { floor: 1, step: 2, index: 1, size: 4 }, (1, 3))]
    #[test_case(LinearBucketBoundsArgs { floor: 1, step: 2, index: 2, size: 4 }, (3, 5))]
    #[test_case(LinearBucketBoundsArgs { floor: 1, step: 2, index: 3, size: 4 }, (5, u64::MAX))]
    #[fuchsia::test(add_test_attr = false)]
    fn test_linear_bucket_bounds_u64(args: LinearBucketBoundsArgs<u64>, bounds: (u64, u64)) {
        assert_eq!(linear_bucket_bounds(args), bounds);
    }

    #[test_case(
        LinearBucketBoundsArgs { floor: -0.5, step: 0.5, index: 0, size: 4 },
        (f64::MIN, -0.5)
    )]
    #[test_case(LinearBucketBoundsArgs { floor: -0.5, step: 0.5, index: 1, size: 4 }, (-0.5, 0.0))]
    #[test_case(LinearBucketBoundsArgs { floor: -0.5, step: 0.5, index: 2, size: 4 }, (0.0, 0.5))]
    #[test_case(
        LinearBucketBoundsArgs { floor: -0.5, step: 0.5, index: 3, size: 4 },
        (0.5, f64::MAX)
    )]
    #[fuchsia::test(add_test_attr = false)]
    fn test_linear_bucket_bounds_f64(args: LinearBucketBoundsArgs<f64>, bounds: (f64, f64)) {
        assert_eq!(linear_bucket_bounds(args), bounds);
    }

    // Check logic for few-bucket histograms. 2-bucket shouldn't occur, but let's treat it
    // well anyway. (Using i64)
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 0, size: 3 }, (i64::MIN, -10))]
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 1, size: 3 }, (-10, -8))]
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 2, size: 3 }, (-8, i64::MAX))]
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 0, size: 2 }, (i64::MIN, -10))]
    #[test_case(LinearBucketBoundsArgs { floor: -10, step: 2, index: 1, size: 2 }, (-10, i64::MAX))]
    #[fuchsia::test(add_test_attr = false)]
    fn test_linear_small_bucket_bounds(args: LinearBucketBoundsArgs<i64>, bounds: (i64, i64)) {
        // floor, step, index, size
        assert_eq!(linear_bucket_bounds(args), bounds);
    }

    // Test cases for i64 exponential
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 0,
            size: 5 },
        (i64::MIN, -10)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 1,
            size: 5 },
        (-10, -8)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 2,
            size: 5
        },
        (-8, -4)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 3,
            size: 5
        },
        (-4, 8)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 4,
            size: 5
        },
        (8, i64::MAX)
    )]
    #[fuchsia::test(add_test_attr = false)]
    fn test_exponential_bucket_bounds_i64(
        args: ExponentialBucketBoundsArgs<i64>,
        bounds: (i64, i64),
    ) {
        assert_eq!(exponential_bucket_bounds(args), bounds);
    }

    // Test cases for u64 exponential
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 0,
            initial_step: 2,
            step_multiplier: 3,
            index: 0,
            size: 5
        },
        (0, 0)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 0,
            initial_step: 2,
            step_multiplier: 3,
            index: 1,
            size: 5
        },
        (0, 2)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 0,
            initial_step: 2,
            step_multiplier: 3,
            index: 2,
            size: 5
        },
        (2, 6)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 0,
            initial_step: 2,
            step_multiplier: 3,
            index: 3,
            size: 5
        },
        (6, 18)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
        floor: 0,
        initial_step: 2,
        step_multiplier: 3,
        index: 4,
        size: 5 },
        (18, u64::MAX)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 1,
            initial_step: 2,
            step_multiplier: 3,
            index: 0,
            size: 5
        },
        (0, 1)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 1,
            initial_step: 2,
            step_multiplier: 3,
            index: 1,
            size: 5
        },
        (1, 3)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 1,
            initial_step: 2,
            step_multiplier: 3,
            index: 2,
            size: 5
        },
        (3, 7)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 1,
            initial_step: 2,
            step_multiplier: 3,
            index: 3,
            size: 5
        },
        (7, 19)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: 1,
            initial_step: 2,
            step_multiplier: 3,
            index: 4,
            size: 5
        },
        (19, u64::MAX)
    )]
    #[fuchsia::test(add_test_attr = false)]
    fn test_exponential_bucket_bounds_u64(
        args: ExponentialBucketBoundsArgs<u64>,
        bounds: (u64, u64),
    ) {
        assert_eq!(exponential_bucket_bounds(args), bounds);
    }

    // Test cases for f64 exponential
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -0.5,
            initial_step: 0.5,
            step_multiplier: 3.0,
            index: 0,
            size: 5 },
        (f64::MIN, -0.5)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -0.5,
            initial_step: 0.5,
            step_multiplier: 3.0,
            index: 1,
            size: 5 },
        (-0.5, 0.0)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -0.5,
            initial_step: 0.5,
            step_multiplier: 3.0,
            index: 2,
            size: 5 },
        (0.0, 1.0)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -0.5,
            initial_step: 0.5,
            step_multiplier: 3.0,
            index: 3,
            size: 5 },
        (1.0, 4.0)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -0.5,
            initial_step: 0.5,
            step_multiplier: 3.0,
            index: 4,
            size: 5 },
            (4.0, f64::MAX)
        )]
    #[fuchsia::test(add_test_attr = false)]
    fn test_exponential_bucket_bounds_f64(
        args: ExponentialBucketBoundsArgs<f64>,
        bounds: (f64, f64),
    ) {
        assert_eq!(exponential_bucket_bounds(args), bounds);
    }

    // Check logic for few-bucket histograms. 2-bucket shouldn't occur, but let's treat it
    // well anyway. (Using i64)
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 0,
            size: 4
        },
        (i64::MIN, -10)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 1,
            size: 4
        },
        (-10, -8)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 2,
            size: 4
        },
        (-8, -4)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 3,
            size: 4
        },
        (-4, i64::MAX)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 0,
            size: 3
        },
        (i64::MIN, -10)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 1,
            size: 3
        },
        (-10, -8)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 2,
            size: 3
        },
        (-8, i64::MAX)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 0,
            size: 2
        },
        (i64::MIN, -10)
    )]
    #[test_case(
        ExponentialBucketBoundsArgs {
            floor: -10,
            initial_step: 2,
            step_multiplier: 3,
            index: 1,
            size: 2
        },
        (-10, i64::MAX)
    )]
    #[fuchsia::test(add_test_attr = false)]
    fn test_exponential_small_bucket_bounds(
        args: ExponentialBucketBoundsArgs<i64>,
        bounds: (i64, i64),
    ) {
        assert_eq!(exponential_bucket_bounds(args), bounds);
    }

    #[fuchsia::test]
    fn render_escrowed_data() {
        let data = InspectDataBuilder::new(
            "a/b/c/d".try_into().unwrap(),
            "test-url",
            Timestamp::from_nanos(123456i64),
        )
        .escrowed(true)
        .build();
        let mut buf = String::new();
        output_schema(&mut buf, &data).unwrap();
        let expected = r#"a/b/c/d:
  metadata:
    name = root
    component_url = test-url
    timestamp = 123456
    escrowed = true
  payload: null
"#;
        assert_eq!(expected, buf);
    }

    fn assert_no_unsafe_control_chars(output: &str, allow_tabs: bool) {
        for c in output.chars() {
            if c == '\n' || (allow_tabs && c == '\t') {
                continue;
            }
            assert!(
                !c.is_control(),
                "found raw control character {c:?} (U+{:04X}) in output:\n{output}",
                c as u32
            );
        }
    }

    #[fuchsia::test]
    fn sanitizes_terminal_control_sequences_in_hierarchy() {
        let long_list = vec![
            "item_with_csi_\x1b[2J\x1b[H_clear_screen_payload_padding_0123456789".to_string(),
            "item_with_osc52_\x1b]52;c;YWJj\x07_clipboard_padding_0123456789".to_string(),
            "item_with_c1_\u{009b}31m\u{009d}0;pwned\u{009c}_padding_0123456789".to_string(),
        ];
        let hierarchy = DiagnosticsHierarchy::new(
            "root\x1b[31m_node",
            vec![
                Property::String(
                    "prop\x1b[2J_name".into(),
                    "val\x1b[31mred\x1b[0m\x1b]52;c;YWJj\x07\x1b]0;title\x1b\\\r\n\t\x08\0\x7f\u{009b}2J\u{009d}0;x\u{009c}".into(),
                ),
                Property::Int("int\x1b[1A".into(), -42),
                Property::Uint("uint\u{009b}32m".into(), 7),
                Property::Double("dbl\x07".into(), 1.5),
                Property::Bool("bool\r\n".into(), true),
                Property::Bytes(
                    "bytes\x1b[33m".into(),
                    b"\x1b[31m\xc2\x9b31m\xc2\x9d0;pwn\xc2\x9c".to_vec(),
                ),
                Property::IntArray("arr\x1b[34m".into(), ArrayContent::Values(vec![1, 2])),
                Property::UintArray(
                    "lin\u{009b}35m".into(),
                    ArrayContent::LinearHistogram(LinearHistogram {
                        floor: 0,
                        step: 10,
                        counts: vec![0, 1, 0],
                        indexes: None,
                        size: 3,
                    }),
                ),
                Property::DoubleArray(
                    "exp\x1b]0;h\x07".into(),
                    ArrayContent::ExponentialHistogram(ExponentialHistogram {
                        floor: 1.0,
                        initial_step: 2.0,
                        step_multiplier: 2.0,
                        counts: vec![0.0, 1.0, 0.0],
                        indexes: None,
                        size: 3,
                    }),
                ),
                Property::StringList(
                    "short_list\x1b[36m".into(),
                    vec!["a\x1b[31mb".into(), "c\u{009b}2Jd".into()],
                ),
                Property::StringList("long_list\u{009d}0;l\x07".into(), long_list),
            ],
            vec![DiagnosticsHierarchy::new(
                "child\u{009b}2J\r\nfake = injected",
                vec![Property::String("k".into(), "v".into())],
                vec![],
            )],
        );

        let mut buf = String::new();
        output_hierarchy(&mut buf, &hierarchy, 0).unwrap();

        assert_no_unsafe_control_chars(&buf, true);
        assert!(buf.contains("root\\u{1b}[31m_node:"));
        assert!(buf.contains(
            r#"prop\u{1b}[2J_name = val\u{1b}[31mred\u{1b}[0m\u{1b}]52;c;YWJj\u{7}\u{1b}]0;title\u{1b}\\r\n\t\u{8}\u{0}\u{7f}\u{9b}2J\u{9d}0;x\u{9c}"#
        ));
        assert!(buf.contains("int\\u{1b}[1A = -42"));
        assert!(buf.contains("uint\\u{9b}32m = 7"));
        assert!(buf.contains("dbl\\u{7} = 1.500000"));
        assert!(buf.contains("bool\\r\\n = true"));
        assert!(buf.contains("bytes\\u{1b}[33m = Binary:"));
        assert!(buf.contains("arr\\u{1b}[34m = [1, 2]"));
        assert!(buf.contains("lin\\u{9b}35m:"));
        assert!(buf.contains("exp\\u{1b}]0;h\\u{7}:"));
        assert!(buf.contains("short_list\\u{1b}[36m = [\"a\\u{1b}[31mb\", \"c\\u{9b}2Jd\"]"));
        assert!(buf.contains("long_list\\u{9d}0;l\\u{7} = ["));
        assert!(buf.contains(
            "\"item_with_csi_\\u{1b}[2J\\u{1b}[H_clear_screen_payload_padding_0123456789\","
        ));
        assert!(
            buf.contains(
                "\"item_with_osc52_\\u{1b}]52;c;YWJj\\u{7}_clipboard_padding_0123456789\","
            )
        );
        assert!(
            buf.contains("\"item_with_c1_\\u{9b}31m\\u{9d}0;pwned\\u{9c}_padding_0123456789\",")
        );
        assert!(buf.contains("child\\u{9b}2J\\r\\nfake = injected:"));
    }

    #[fuchsia::test]
    fn sanitizes_schema_metadata_and_format_path() {
        use diagnostics_data::{InspectError, InspectHandleName};

        let data = InspectDataBuilder::new(
            "a/b/c".try_into().unwrap(),
            "fuchsia-pkg://evil\x1b[31m#meta/app.cm\x07",
            Timestamp::from_nanos(42),
        )
        .with_name(InspectHandleName::name("tree\x1b]52;c;YWJj\x07"))
        .with_errors(vec![InspectError { message: "err\u{009b}2J\r\nspoof".into() }])
        .with_hierarchy(DiagnosticsHierarchy::new("root", vec![], vec![]))
        .build();

        let mut buf = String::new();
        output_schema(&mut buf, &data).unwrap();
        assert_no_unsafe_control_chars(&buf, false);
        assert!(buf.contains("errors = err\\u{9b}2J\\r\\nspoof"));
        assert!(buf.contains("name = tree\\u{1b}]52;c;YWJj\\u{7}"));
        assert!(buf.contains("component_url = fuchsia-pkg://evil\\u{1b}[31m#meta/app.cm\\u{7}"));

        let data_filename = InspectDataBuilder::new(
            "a/b/c".try_into().unwrap(),
            "test-url",
            Timestamp::from_nanos(42),
        )
        .with_name(InspectHandleName::filename("file\x1b[2J.inspect"))
        .build();
        let mut filename_buf = String::new();
        output_schema(&mut filename_buf, &data_filename).unwrap();
        assert_no_unsafe_control_chars(&filename_buf, false);
        assert!(filename_buf.contains("filename = file\\u{1b}[2J.inspect"));

        let mut format_buf = String::new();
        format(
            &mut format_buf,
            "path\x1b[31m/moniker\u{009d}0;x\u{009c}",
            DiagnosticsHierarchy::new("root", vec![], vec![]),
        )
        .unwrap();
        assert_no_unsafe_control_chars(&format_buf, false);
        assert!(format_buf.contains("path\\u{1b}[31m/moniker\\u{9d}0;x\\u{9c}:"));
    }

    #[fuchsia::test]
    fn preserves_benign_utf8_and_printable_strings() {
        let hierarchy = DiagnosticsHierarchy::new(
            "root_café",
            vec![
                Property::String("greeting_🚀".into(), "こんにちは, café résumé! [ok]".into()),
                Property::StringList(
                    "labels".into(),
                    vec!["alpha-1".into(), "日本語".into(), "emoji 🎉".into()],
                ),
            ],
            vec![],
        );

        let mut buf = String::new();
        output_hierarchy(&mut buf, &hierarchy, 0).unwrap();
        assert_eq!(
            buf,
            "root_café:\n  greeting_🚀 = こんにちは, café résumé! [ok]\n  labels = [\"alpha-1\", \"日本語\", \"emoji 🎉\"]\n"
        );
    }
}
