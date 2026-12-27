//! What Snowflake's `CHECK_JSON`, `TO_JSON(TRY_PARSE_JSON(…))` and casts of a
//! `FLOAT` gave (recorded 2026-12-25), as tests of [`super::json`].

use super::json::{Broken, Duplicates, Json, parse, read_values, records, records_all};
use crate::as_text::float;

/// A text and its value as `TO_JSON` writes it; `-` is SQL NULL.
const VALUES: &[(&str, &str)] = &[
    ("", "-"),
    ("  ", "-"),
    ("undefined", "-"),
    ("Undefined", "-"),
    ("TRUE", "true"),
    ("Null", "null"),
    ("Infinity", "Infinity"),
    ("-Inf", "-Infinity"),
    ("+inf", "Infinity"),
    ("nan", "NaN"),
    ("  1  ", "1"),
    ("\u{c}1\r\n", "1"),
    ("\u{a0}1", "1"),
    ("\u{feff}1", "1"),
    // One comma after the value.
    ("1,", "1"),
    ("[1],", "[1]"),
    (",", "null"),
    (" , ", "null"),
    ("\"a\",", "\"a\""),
    // Numbers.
    ("0x10", "16"),
    ("0XFF", "255"),
    ("0x1.5", "1.312500000000000e+00"),
    ("0xAB.CD", "1.718007812500000e+02"),
    ("+1", "1"),
    ("- 1", "-1"),
    (".5", "0.5"),
    ("-.5", "-0.5"),
    ("5.", "5"),
    ("-.", "0"),
    (".e5", "0.000000000000000e+00"),
    ("1.e5", "1.000000000000000e+05"),
    ("007", "7"),
    ("-00.5", "-0.5"),
    ("1.50", "1.5"),
    ("1.0", "1"),
    ("-0.0", "0"),
    ("-0.0e0", "-0.000000000000000e+00"),
    ("1E5", "1.000000000000000e+05"),
    ("1E-3", "1.000000000000000e-03"),
    ("1.912e2", "1.912000000000000e+02"),
    ("1e999", "Infinity"),
    ("-1e999", "-Infinity"),
    ("1e-500", "0.000000000000000e+00"),
    ("4.9e-324", "4.940656458412465e-324"),
    (
        "123456789012345678901234567890123456789",
        "123456789012345678901234567890123456789",
    ),
    (
        "170141183460469231731687303715884105727",
        "170141183460469231731687303715884105727",
    ),
    (
        "170141183460469231731687303715884105728",
        "1.701411834604692e+38",
    ),
    (
        "-170141183460469231731687303715884105728",
        "-170141183460469231731687303715884105728",
    ),
    (
        "12345678901234567890.1234567890123456789",
        "12345678901234567890.1234567890123456789",
    ),
    (
        "0.1234567890123456789012345678901234567",
        "0.1234567890123456789012345678901234567",
    ),
    (
        "0.12345678901234567890123456789012345678",
        "1.234567890123457e-01",
    ),
    ("0.10000000000000000000000000000000000000000", "0.1"),
    (
        "100000000000000000000000000000000000000.0",
        "100000000000000000000000000000000000000",
    ),
    // Arrays with places left out.
    ("[ ]", "[]"),
    ("[,]", "[undefined]"),
    ("[,,]", "[undefined,undefined]"),
    ("[1,]", "[1,undefined]"),
    ("[,1]", "[undefined,1]"),
    ("[,1,]", "[undefined,1,undefined]"),
    ("[1,,2]", "[1,undefined,2]"),
    ("[1,,]", "[1,undefined,undefined]"),
    ("[undefined]", "[undefined]"),
    ("[NaN, Infinity]", "[NaN,Infinity]"),
    // Objects.
    ("{ }", "{}"),
    ("{\"a\":1,}", "{\"a\":1}"),
    ("{\"a\":undefined}", "{\"a\":null}"),
    ("{a: 1}", "{\"a\":1}"),
    ("{'a':'b'}", "{\"a\":\"b\"}"),
    ("{_a1:1}", "{\"_a1\":1}"),
    ("{null:1}", "{\"null\":1}"),
    ("{\"\":1}", "{\"\":1}"),
    (
        "{\"b\": 1, \"a\": 2, \"B\": 3, \"é\": 4}",
        "{\"B\":3,\"a\":2,\"b\":1,\"é\":4}",
    ),
    // Strings.
    ("'a\"b'", "\"a\\\"b\""),
    ("\"a\\'b\"", "\"a'b\""),
    ("\"tab\tin\"", "\"tab\\tin\""),
    ("\"a\\\nb\"", "\"ab\""),
    ("\"a\\q\"", "\"aq\""),
    ("\"\\/\\b\\f\\r\\n\\t\"", "\"/\\b\\f\\r\\n\\t\""),
    ("\"\\a\\e\\v\"", "\"\\u0007\\u001b\\u000b\""),
    ("\"\\x41\\xe9\"", "\"Aé\""),
    ("\"\\0\"", "\"\\u0000\""),
    ("\"\\18\"", "\"\\u00018\""),
    ("\"\\1012\"", "\"A2\""),
    ("\"\\377\"", "\"ÿ\""),
    ("\"\\ud83d\\ude00\"", "\"😀\""),
    ("\"\\ud83d\"", "\"\u{fffd}\""),
    ("\"\\ud83dx\"", "\"\u{fffd}x\""),
    ("\"\\ud83d\\u0041\"", "\"\u{fffd}A\""),
    ("\"\\udE00\"", "\"\u{fffd}\""),
];

/// A text and what follows `Error parsing JSON: `.
const ERRORS: &[(&str, &str)] = &[
    // Words.
    ("nonsense", "unknown keyword \"nonsense\", pos 9"),
    ("a b", "unknown keyword \"a\", pos 2"),
    ("infinit", "unknown keyword \"infinit\", pos 8"),
    ("-NaN", "unknown keyword \"-NaN\", pos 5"),
    ("+null", "invalid sign before keyword \"null\", pos 6"),
    ("[tru]", "unknown keyword \"tru\", pos 5"),
    ("{\"a\":tru}", "unknown keyword \"tru\", pos 9"),
    ("[1,\n2,\n x]", "unknown keyword \"x\", line 3, pos 3"),
    // Numbers.
    ("-", "no number after a sign, pos 2"),
    ("--1", "stray minus sign, pos 2"),
    ("+-1", "stray plus sign, pos 2"),
    ("[-]", "stray minus sign, pos 3"),
    ("[- ]", "stray minus sign, pos 4"),
    ("1e", "missing decimal exponent digits: '1e', pos 3"),
    ("1e+x", "missing decimal exponent digits: '1e+', pos 4"),
    ("[1.5e]", "missing decimal exponent digits: '1.5e', pos 6"),
    ("1.5.2", "garbage in the numeric literal: 1.5.2 , pos 6"),
    ("[1.5.2,3]", "garbage in the numeric literal: 1.5.2,, pos 7"),
    ("{\"a\":12a}", "garbage in the numeric literal: 12a}, pos 9"),
    ("-0x10", "garbage in the numeric literal: -0x10 , pos 6"),
    ("0x1g", "garbage in the numeric literal: 0x1g , pos 5"),
    ("..", "garbage in the numeric literal: .. , pos 3"),
    (".", "not a number: '.', pos 2"),
    (
        "0x",
        "hexadecimal integer number conversion error: 0x, pos 3",
    ),
    // Arrays and objects.
    ("[", "incomplete array value, pos 2"),
    ("[1, 2", "incomplete array value, pos 6"),
    ("[1,\n", "incomplete array value, line 2, pos 1"),
    ("[1 2]", "missing comma, pos 4"),
    ("[1\n2]", "missing comma, line 2, pos 1"),
    ("[\"a\" \"b\"]", "missing comma, pos 6"),
    ("[1:2]", "misplaced colon, pos 3"),
    ("[1 [2]]", "misplaced [, pos 4"),
    ("[}", "misplaced }, pos 2"),
    ("{", "incomplete object value, pos 2"),
    ("{\"a\":", "incomplete object value, pos 6"),
    ("{\"a\":1,\"b\"", "incomplete object value, pos 11"),
    ("{,}", "misplaced comma, pos 2"),
    ("{:1}", "misplaced colon, pos 2"),
    ("{[1]:2}", "misplaced [, pos 2"),
    ("{\"a\"}", "misplaced }, pos 5"),
    ("{\"a\":}", "misplaced }, pos 6"),
    ("{\"a\":\n}", "misplaced }, line 2, pos 1"),
    ("{\"a\",1}", "misplaced comma, pos 5"),
    ("{\"a\"{}}", "misplaced {, pos 5"),
    ("{\"a\":1,,\"b\":2}", "misplaced comma, pos 8"),
    ("{\"a\"::1}", "misplaced colon, pos 6"),
    ("{\"a\" 1}", "missing colon, pos 6"),
    ("{a-b:1}", "missing colon, pos 3"),
    ("{\"a\":1 \"b\":2}", "missing comma, pos 8"),
    ("{1:2}", "object attribute name cannot be a number, pos 2"),
    (
        "{-1:1}",
        "invalid minus sign in object attribute name, pos 2",
    ),
    (
        "{+1:1}",
        "invalid plus sign in object attribute name, pos 2",
    ),
    (
        "{\"a\": 1, \"a\": 2}",
        "duplicate object attribute \"a\", pos 12",
    ),
    ("{\"a\":1,a:2}", "duplicate object attribute \"a\", pos 9"),
    (
        "{\"a\":1,\n\"a\":2}",
        "duplicate object attribute \"a\", line 2, pos 3",
    ),
    // Strings.
    ("\"abc", "unfinished string, pos 5"),
    ("\n\n\"abc", "unfinished string, line 3, pos 5"),
    ("\"a\\", "unfinished string, pos 4"),
    ("'a\"", "unfinished string, pos 4"),
    ("\"a\nb\"", "unterminated string, line 2, pos 0"),
    ("\"a\rb\"", "unterminated string, pos 3"),
    (
        "\"a\\u12\"",
        "hex digit is expected in \\u???? escape sequence, pos 7",
    ),
    (
        "\"\\x\"",
        "hex digit is expected in \\x?? escape sequence, pos 4",
    ),
    (
        "\"\\x4\"",
        "hexadecimal digit is expected in \\x?? escape sequence, pos 5",
    ),
    ("\"\\400\"", "octal character code is too large, pos 5"),
    // Other characters.
    ("@", "invalid character outside of a string: '@', pos 1"),
    ("\\", "invalid character outside of a string: '\\\\', pos 1"),
    (
        "{\"a\":1;}",
        "invalid character outside of a string: ';', pos 7",
    ),
    (
        "{a$:1}",
        "invalid character outside of a string: '$', pos 3",
    ),
    ("é", "invalid character outside of a string: U+00E9, pos 2"),
    (
        "{é:1}",
        "invalid character outside of a string: U+00E9, pos 3",
    ),
    ("]", "misplaced ], pos 1"),
    (":", "misplaced colon, pos 1"),
    // After the value.
    ("1 2", "garbage after valid input document"),
    ("1,2", "garbage after valid input document"),
    ("1]", "garbage after valid input document"),
    ("1}", "garbage after valid input document"),
    ("1 ]", "misplaced ], pos 3"),
    ("1, ]", "misplaced ], pos 4"),
    ("[1], ]", "misplaced ], pos 6"),
    ("\"a\"]", "misplaced ], pos 4"),
    ("{}}", "misplaced }, pos 3"),
    ("12:30", "garbage after valid input document"),
    ("\"a\":1", "garbage after valid input document"),
    ("[1] /", "garbage after valid input document"),
    ("\"a\" /", "garbage after valid input document"),
    ("1[", "garbage after valid input document"),
    ("1 // x", "garbage after valid input document"),
    ("1 \"", "garbage after valid input document"),
    ("[1]x", "garbage after valid input document"),
    ("[1]:", "garbage after valid input document"),
    ("[1],2", "garbage after valid input document"),
    ("\"a\" 1", "garbage after valid input document"),
    ("[]]", "misplaced ], pos 3"),
    ("\"a\"]", "misplaced ], pos 4"),
    (
        "\"a\"/*x*/",
        "invalid character outside of a string: '/', pos 4",
    ),
    ("1 \"a\"", "more than one document in the input"),
    ("[1] [2]", "more than one document in the input"),
    ("[1],,", "more than one document in the input"),
    ("1,,", "more than one document in the input"),
    (",,", "more than one document in the input"),
    (",1", "garbage after valid input document"),
    ("1,[", "garbage after valid input document"),
    ("1,\"a\"", "more than one document in the input"),
    ("\"a\",\"b\"", "more than one document in the input"),
];

/// A number and the text of a cast from `FLOAT` to `VARCHAR`.
const FLOATS: &[(f64, &str)] = &[
    (0.333_333_333_333_333_3, "0.3333333333"),
    (0.666_666_666_666_666_6, "0.6666666667"),
    (3.333_333_333_333_333_5, "3.333333333"),
    (33.333_333_333_333_336, "33.333333333"),
    (0.012_345_678_901_234_567, "0.0123456789"),
    (0.000_012_345_678_901_234_567, "1.23456789e-05"),
    (12_345.678_901_234_567, "12345.678901235"),
    (123_456_789_012.345_67, "123456789012.346"),
    (1_234_567_890_123_456.0, "1.23456789012346e+15"),
    (999_999_999_999_999.0, "999999999999999"),
    (999_999_999_999_999.5, "1e+15"),
    (0.999_999_999_99, "1"),
    (0.300_000_000_000_000_04, "0.3"),
    (191.2, "191.2"),
    (-2.5, "-2.5"),
    (1e10, "10000000000"),
    (1e22, "1e+22"),
    (1e-4, "0.0001"),
    (1e-7, "1e-07"),
    (5e-324, "4.940656458e-324"),
    (f64::MAX, "1.79769313486232e+308"),
    (0.0, "0"),
    (-0.0, "-0"),
    (f64::INFINITY, "inf"),
    (f64::NEG_INFINITY, "-inf"),
    (f64::NAN, "NaN"),
];

#[test]
fn texts_are_read_as_snowflake_reads_them() {
    for (text, want) in VALUES.iter().chain(MORE_VALUES) {
        let got = match parse(text, Duplicates::Reject) {
            Ok(value) => value.map_or_else(|| "-".to_string(), |v| v.compact()),
            Err(e) => e.message,
        };
        assert_eq!(got, *want, "{text:?}");
    }
}

#[test]
fn texts_fail_as_on_snowflake() {
    for (text, want) in ERRORS.iter().chain(MORE_ERRORS) {
        let got = match parse(text, Duplicates::Reject) {
            Ok(value) => format!("{value:?}"),
            Err(e) => {
                assert_eq!((e.code.as_str(), e.sqlstate.as_str()), ("100069", "22P02"));
                e.message
            }
        };
        assert_eq!(got, format!("Error parsing JSON: {want}"), "{text:?}");
    }
}

#[test]
fn floats_are_written_as_a_cast_to_varchar_does() {
    for (v, want) in FLOATS {
        assert_eq!(float(*v), *want, "{v:e}");
    }
}

/// Recorded from Snowflake 2026-12-25.
#[test]
#[allow(clippy::unwrap_used)]
fn a_file_has_values_one_after_another() {
    let values = |text: &str| {
        let all = records(text, Duplicates::Reject, false).unwrap();
        all.iter().map(Json::compact).collect::<Vec<_>>()
    };
    assert_eq!(values("{\"a\":1},{\"a\":2}"), ["{\"a\":1}", "{\"a\":2}"]);
    assert_eq!(values("1 2"), ["1", "2"]);
    // Nothing has to be between two values that can't be one.
    assert_eq!(values("1 -2\n"), ["1", "-2"]);
    assert_eq!(values("1\"a\"\n"), ["1", "\"a\""]);
    assert_eq!(values("\"a\"1\n"), ["\"a\"", "1"]);
    assert_eq!(values("{\"a\":1}{\"a\":2}\n"), ["{\"a\":1}", "{\"a\":2}"]);
    assert_eq!(values("[1][2]\n"), ["[1]", "[2]"]);
    assert_eq!(values("\n {\"a\":1}\n\n"), ["{\"a\":1}"]);
    // A comma without a value before it stands for one.
    assert_eq!(values(","), ["null"]);
    assert_eq!(values("1,,\n"), ["1", "null"]);
    for (text, reason, line, character, row, start) in [
        // The literal goes on to the line break after it.
        // The line of a comma counts.
        ("1\n,\n{bad}", "misplaced }", 3, 5, 1, 2),
        ("1-2\n", "garbage in the numeric literal: 1-2\n", 2, 0, 0, 1),
        (
            "1.2.3\n",
            "garbage in the numeric literal: 1.2.3\n",
            2,
            0,
            0,
            1,
        ),
        ("truefalse\n", "unknown keyword \"truefalse\"", 2, 0, 0, 1),
        ("{\"a\": 1\n", "incomplete object value", 2, 1, 0, 1),
        ("{\"a\":1}x", "unknown keyword \"x\"", 1, 9, 1, 1),
        ("{\"a\":1}\nabc\n", "unknown keyword \"abc\"", 3, 0, 1, 1),
        ("{\"a\":1}}", "misplaced }", 1, 8, 1, 1),
        (
            "{\"a\":1}{\"b\": tru}",
            "unknown keyword \"tru\"",
            1,
            17,
            1,
            1,
        ),
        (
            "{\n \"a\": 1,\n \"a\": 2\n}",
            "duplicate object attribute \"a\"",
            3,
            4,
            0,
            1,
        ),
    ] {
        let broken = Broken {
            reason: reason.into(),
            line,
            character,
        };
        let found = records(text, Duplicates::Reject, false).unwrap_err();
        assert_eq!(
            (found.broken, found.row, found.start),
            (broken, row, start),
            "{text}"
        );
    }
}

/// Texts recorded with `COPY INTO` in mind, some of them again.
const MORE_VALUES: &[(&str, &str)] = &[
    ("1.", "1"),
    (".5", "0.5"),
    ("+1", "1"),
    ("010", "10"),
    ("-00.5", "-0.5"),
    ("00", "0"),
    ("-0.0", "0"),
    ("0x1F", "31"),
    ("0x1F.5", "3.131250000000000e+01"),
    (".e1", "0.000000000000000e+00"),
    ("1.e1", "1.000000000000000e+01"),
    ("1e999", "Infinity"),
    ("inf", "Infinity"),
    ("-Infinity", "-Infinity"),
    ("nan", "NaN"),
    (
        "99999999999999999999999999999999999999.5",
        "1.000000000000000e+38",
    ),
    ("{\"a\": 1,}", "{\"a\":1}"),
    ("{a: 1}", "{\"a\":1}"),
    ("{'a': 1}", "{\"a\":1}"),
    ("{true: 1}", "{\"true\":1}"),
    ("{\"\":1}", "{\"\":1}"),
    ("[1,,2]", "[1,undefined,2]"),
    ("[1,]", "[1,undefined]"),
    ("[,]", "[undefined]"),
    ("[,1]", "[undefined,1]"),
    ("[,,]", "[undefined,undefined]"),
    ("[1,,]", "[1,undefined,undefined]"),
    ("[undefined]", "[undefined]"),
    ("{\"a\":undefined,\"b\":1}", "{\"a\":null,\"b\":1}"),
    (",", "null"),
    ("1,", "1"),
    ("TRUE", "true"),
    ("Null", "null"),
    ("'it\\'s'", "\"it's\""),
    ("\"a\\qb\"", "\"aqb\""),
    ("\"a\\x41b\"", "\"aAb\""),
    ("\"a\\101b\"", "\"aAb\""),
    ("\"a\tb\"", "\"a\\tb\""),
];

const MORE_ERRORS: &[(&str, &str)] = &[
    ("{\"a\": }", "misplaced }, pos 7"),
    ("{\"a\" 1}", "missing colon, pos 6"),
    ("{\"a\": 1", "incomplete object value, pos 8"),
    ("{\"a\"", "incomplete object value, pos 5"),
    ("{\"a\":", "incomplete object value, pos 6"),
    ("{\"a\":1,", "incomplete object value, pos 8"),
    ("{", "incomplete object value, pos 2"),
    ("{1: 2}", "object attribute name cannot be a number, pos 2"),
    ("[1, 2", "incomplete array value, pos 6"),
    ("[", "incomplete array value, pos 2"),
    ("[1 2]", "missing comma, pos 4"),
    ("{\"a\": 1 \"b\": 2}", "missing comma, pos 9"),
    ("{\"a\":\"b\"c}", "missing comma, pos 9"),
    ("{a b: 1}", "missing colon, pos 4"),
    ("{a-b: 1}", "missing colon, pos 3"),
    ("{a.b: 1}", "missing colon, pos 3"),
    (
        "{a1_$: 1}",
        "invalid character outside of a string: '$', pos 5",
    ),
    ("abc", "unknown keyword \"abc\", pos 4"),
    ("nulls", "unknown keyword \"nulls\", pos 6"),
    ("-a", "unknown keyword \"-a\", pos 3"),
    ("-", "no number after a sign, pos 2"),
    ("--1", "stray minus sign, pos 2"),
    (".", "not a number: '.', pos 2"),
    ("1e", "missing decimal exponent digits: '1e', pos 3"),
    ("12abc", "garbage in the numeric literal: 12abc , pos 6"),
    ("1_000", "garbage in the numeric literal: 1_000 , pos 6"),
    ("1.5.5", "garbage in the numeric literal: 1.5.5 , pos 6"),
    ("0xZ", "garbage in the numeric literal: 0xZ , pos 4"),
    (
        "0x",
        "hexadecimal integer number conversion error: 0x, pos 3",
    ),
    ("\"abc", "unfinished string, pos 5"),
    ("\"\\", "unfinished string, pos 3"),
    ("{'a\": 1}", "unfinished string, pos 9"),
    (
        "\"a\\u12G4\"",
        "hex digit is expected in \\u???? escape sequence, pos 7",
    ),
    ("\"a\nb\"", "unterminated string, line 2, pos 0"),
    ("\"a\rb\"", "unterminated string, pos 3"),
    ("}", "misplaced }, pos 1"),
    ("]", "misplaced ], pos 1"),
    (":", "misplaced colon, pos 1"),
    ("{,}", "misplaced comma, pos 2"),
    ("{\"a\":1,,\"b\":2}", "misplaced comma, pos 8"),
    ("{:1}", "misplaced colon, pos 2"),
    ("[1:2]", "misplaced colon, pos 3"),
    ("[\"a\":1]", "misplaced colon, pos 5"),
    ("[}", "misplaced }, pos 2"),
    ("{]", "misplaced ], pos 2"),
    ("[1,2}", "misplaced }, pos 5"),
    ("{\"a\":1]", "misplaced ], pos 7"),
    ("{[1]:2}", "misplaced [, pos 2"),
    ("{{}}", "misplaced {, pos 2"),
    ("{\"a\": 1}}", "misplaced }, pos 9"),
    ("{\"a\": 1} x", "garbage after valid input document"),
    ("1 2", "garbage after valid input document"),
    ("null null", "garbage after valid input document"),
    ("1, 2", "garbage after valid input document"),
    ("1,,", "more than one document in the input"),
    ("{\"a\"}", "misplaced }, pos 5"),
    ("{\"a\":,}", "misplaced comma, pos 6"),
    ("++1", "stray plus sign, pos 2"),
    (
        "0x1ffffffffffffffffffffffffffffffffff",
        "hexadecimal integer number conversion error: \
                 0x1ffffffffffffffffffffffffffffffffff, pos 38",
    ),
    (
        "/* c */ 1",
        "invalid character outside of a string: '/', pos 1",
    ),
    (
        "{\"a\":1;\"b\":2}",
        "invalid character outside of a string: ';', pos 7",
    ),
    (
        "\u{e9}",
        "invalid character outside of a string: U+00E9, pos 2",
    ),
    ("{\"\u{e9}\": }", "misplaced }, pos 8"),
    (
        "{\"a\": 1, \"a\": 2}",
        "duplicate object attribute \"a\", pos 12",
    ),
];

/// Files with broken values, in which `~` is a line break and `#` a
/// backslash, without and with `STRIP_OUTER_ARRAY`: the values that
/// `ON_ERROR = CONTINUE` loads with their numbers in the file, and the places
/// of the errors that `VALIDATION_MODE = RETURN_ALL_ERRORS` lists
/// (recorded 2026-12-25).
const BROKEN_FILES: &[(bool, &str, &str, &str)] = &[
    (false, r#"[{"a":[1},2]~3"#, "2=3", "1,9 r0"),
    (false, r#"[{"a":x,"b":[1},2]~3"#, "2=3", "1,8 r0"),
    (false, r#"[[{"a":1],2],3]~4"#, "2=3 4=4", "1,9 r0; 1,15 r2"),
    (
        false,
        "[[x},2],3]~4",
        "2=2 4=3 6=4",
        "1,4 r0; 1,7 r2; 1,10 r4",
    ),
    (false, "1 : 2}~5", "1=1 3=5", "1,3 r1"),
    (false, r#"1 : 2~{"a":4}}~5"#, "1=1 3=5", "1,3 r1"),
    (false, ":~5", "", "1,1 r0"),
    (false, "[1 : 2]~5", "2=5", "1,4 r0"),
    (false, "[1 : 2}]~5", "3=5", "1,4 r0; 1,8 r1"),
    (false, r#"{"a":1 : 2}~5}~6"#, "2=5 4=6", "1,8 r0; 2,2 r2"),
    (
        false,
        r#"{"a":{"b" : 1 : 2}}~5}~6"#,
        "2=5 4=6",
        "1,15 r0; 2,2 r2",
    ),
    (false, r#"{"a":x,"b":"q}"}~5"#, "2=5", "1,7 r0"),
    (false, r#"[1 {"a":1}]~5"#, "2=5", "1,4 r0"),
    (false, r#"{"a":1 {"b":2}}~5"#, "2=5", "1,8 r0"),
    (false, r#"{"a":1~{"a":2}~{"a":3}"#, "", "2,1 r0"),
    (false, r#"{"a":01x}~5"#, "2=5", "1,9 r0"),
    (false, "1x2~5", "2=5", "2,0 r0"),
    (
        false,
        r#"{"a":[1,}~{"a":4}]}~{"a":5}~6"#,
        r#"2={"a":4} 5={"a":5} 6=6"#,
        "1,9 r0; 2,8 r2; 2,9 r3",
    ),
    (
        false,
        r#"{"a":"x~{"a":2}~{"a":3}}~{"a":4}"#,
        r#"2={"a":4}"#,
        "2,0 r0",
    ),
    (
        false,
        r#"{"a":"x~"}~{"a":3}~}~{"a":4}"#,
        r#"2={"a":4}"#,
        "2,0 r0",
    ),
    (false, r#""x~1~{"a":4}"#, r#"2=1 3={"a":4}"#, "2,0 r0"),
    (false, r#"{"a":1,"a":2}~{"a":3}"#, r#"2={"a":3}"#, "1,10 r0"),
    (
        false,
        r#"x y z~{"a":4}"#,
        r#"4={"a":4}"#,
        "1,2 r0; 1,4 r1; 2,0 r2",
    ),
    (false, r##""#xzz"~5"##, "2=5", "1,4 r0"),
    (false, r##"{"a":"#xzz}"}~5"##, "2=5", "1,9 r0"),
    (false, r##""#400z"~5"##, "2=5", "1,5 r0"),
    (false, "1,,2", "1=1 2=null 3=2", ""),
    (false, "[1],~[2]~3", "1=[1] 2=[2] 3=3", ""),
    (false, "&~5", "", "1,1 r0"),
    (false, r#"-{"a":1}~5"#, "2=5", "1,2 r0"),
    (false, r#"- {"a":1}~5"#, "2=5", "1,3 r0"),
    (false, r#"-"x"~5"#, "2=5", "1,2 r0"),
    (false, "-}~5", "2=5", "1,2 r0"),
    (false, "- }~5", "2=5", "1,3 r0"),
    (false, "--1~5", "2=5", "1,2 r0"),
    (false, "[1,-]~5", "2=5", "1,5 r0"),
    (true, "[1,-]~5", "1=1 3=5", "1,5 r1"),
    (true, "[1,- ]~5", "1=1 3=5", "1,6 r1"),
    (true, "[1, &]~5", "1=1 3=5", "1,5 r1"),
    (true, "[1, & ]~5~6", "1=1 3=5 4=6", "1,5 r1"),
    (false, "[1, &, 3]~5", "2=5", "1,5 r0"),
    (true, "[1,2~3", "1=1 2=2 3=3", ""),
    (true, "[1 2]~5", "1=1 2=2", "2,1 r2"),
    (true, "[1]~[2]~3", "1=1 3=3", "2,1 r1"),
    (true, "[1],2~3", "1=1 3=3", "1,4 r1"),
    (true, "[1] 2 3 4", "1=1 3=3 4=4", "1,5 r1"),
    (true, r#"{"a":1}~[2]~3"#, r#"1={"a":1} 2=2"#, "3,1 r2"),
    (true, "[1,[2,x],3]~4,5", "1=1 3=3 5=5", "1,8 r1; 2,1 r3"),
    (true, "[1,2}~3]~5", "1=1 2=2 4=3", "1,5 r2; 3,1 r4"),
    (true, r#"[1,{"a":[1},3]~5"#, "1=1 3=3", "1,11 r1; 2,1 r3"),
    (
        true,
        r#"[[{"a":1],2],3]~4"#,
        "2=2 5=4",
        "1,9 r0; 1,13 r2; 1,15 r3",
    ),
    (true, "[[x},2],3]~4", "2=2 5=4", "1,4 r0; 1,8 r2; 1,10 r3"),
    (true, "[1 : 2]~5", "1=1 3=5", "1,4 r1"),
    (true, "[1 : 2}]~5", "1=1", "1,4 r1; 2,1 r2"),
    (true, "[[1]]~5~6", "1=[1] 3=6", "2,1 r1"),
    (true, "[]~5~6", "2=6", "2,1 r0"),
    (true, r#"[1,"x~2]~3"#, "1=1 3=2", "2,0 r1; 3,1 r3"),
    (true, "1]~[2]~[3]", "1=1 3=2", "1,2 r1; 3,1 r3"),
    (true, "[1]:2}~3", "1=1 4=3", "1,4 r1; 1,6 r2"),
    (true, "[1]}~3", "1=1 3=3", "1,4 r1"),
    (true, "[1]x~3", "1=1 3=3", "1,4 r1"),
    (true, "[1,,2]", "1=1 2=null 3=2", ""),
    (true, "[1,]~", "1=1", ""),
    (true, "[,1]", "1=null 2=1", ""),
    (true, "[,]", "1=null", ""),
    (true, "[1, &, 3]~5", "1=1", "1,5 r1; 2,1 r2"),
    (true, r#"[1]~{"a":1}~{"a":2}"#, r#"1=1 3={"a":2}"#, "2,1 r1"),
];

#[test]
fn a_file_goes_on_after_its_broken_values() {
    for (strip, text, values, errors) in BROKEN_FILES {
        let file = text.replace('~', "\n").replace('#', "\\");
        let mut found = Vec::new();
        read_values(
            &file,
            Duplicates::Reject,
            (*strip, false),
            &mut |value, _| {
                if let Err(e) = value {
                    let Broken {
                        line, character, ..
                    } = e.broken;
                    found.push(format!("{line},{character} r{}", e.row));
                }
                true
            },
        );
        assert_eq!(found.join("; "), *errors, "{strip} {text}");
        let all = records_all(&file, Duplicates::Reject, *strip);
        let loaded = all
            .values
            .iter()
            .map(|(row, v)| format!("{row}={}", v.stored()));
        assert_eq!(
            loaded.collect::<Vec<_>>().join(" "),
            *values,
            "{strip} {text}"
        );
        let first = records(&file, Duplicates::Reject, *strip).err();
        assert_eq!(
            (all.first, all.broken > 0),
            (first.clone(), first.is_some())
        );
        assert_eq!(all.broken, found.len() as u64);
    }
    // A file of nothing but errors is read once.
    let braces = "}".repeat(1_000_000);
    assert_eq!(
        records_all(&braces, Duplicates::Reject, false).broken,
        1_000_000
    );
}
