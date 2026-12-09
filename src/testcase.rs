/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use std::borrow::Cow;
use std::fmt::Display;
#[cfg(test)]
use std::time::Duration;

use jsonschema::Draft;
use serde::Serialize;
use serde::Serializer;
use serde::ser::SerializeMap;
use serde_json::Value;
use serde_json::json;

use crate::config::OutputStreamControl;
use crate::config::TestCaseConfig;
use crate::diff::DiffTool;
use crate::escaping::strip_colors_bytes;
use crate::expectation::Expectation;
use crate::newline::replace_crlf;
use crate::output::ExitStatus;
use crate::output::Output;
use crate::validation::JsonSchemaBody;
use crate::validation::JsonSchemaFailure;
use crate::validation::JsonSchemaFailureKind;
use crate::validation::ValidationBody;
use crate::validation::ValidationFailure;

pub type Result<T> = anyhow::Result<T, TestCaseError>;

/// An aggregate that unifies all ingredients for a test: a title
/// of the expected and intended state of the world; what a specific
/// command line should output and why
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct TestCase {
    /// A human readable description that clarifies the intention
    pub title: String,

    /// The valid shell expression that is to be executed
    pub shell_expression: String,

    /// Mode-specific test body: output expectations or interactive directives.
    #[serde(rename = "expectations")]
    pub body: ValidationBody,

    /// The expected exit code of the execution
    #[serde(serialize_with = "serialize_always_as_value")]
    pub exit_code: Option<i32>,

    /// The line number of this test in the original file (starting at 1)
    pub line_number: usize,

    /// Configuration that influences the behavior of this test-case
    #[serde(skip_serializing_if = "TestCaseConfig::is_empty")]
    pub config: TestCaseConfig,
}

impl TestCase {
    /// Validate that the outcome of an execution matches with the assumed
    /// outcome in regards to exit code and (STDOUT) output, or return an
    /// [`TestCaseError`]
    pub fn validate(&self, output: &Output) -> Result<()> {
        // The exit code is validated for every output, including ones with a
        // pre-computed `validation_result`: an interactive session that failed
        // its directives *and* exited non-zero reports both, exit code first.
        if let ExitStatus::Code(exit_code) = output.exit_code {
            let expected = self.exit_code.unwrap_or(0);
            if exit_code != expected {
                return Err(TestCaseError::InvalidExitCode {
                    actual: exit_code,
                    expected,
                });
            }
        }

        self.validate_output(output)
    }

    /// Validate that the output of an execution matches the body of this
    /// testcase, regardless of the exit code, or return an [`TestCaseError`]
    pub fn validate_output(&self, output: &Output) -> Result<()> {
        // If the executor pre-computed a validation outcome (e.g. interactive
        // mode), it takes precedence over re-validating the body.
        if let Some(ref failure) = output.validation_result {
            if match failure {
                ValidationFailure::MalformedOutput(diff) => diff.has_differences(),
                ValidationFailure::InteractiveFailed(diff) => diff.has_failures(),
                ValidationFailure::JsonSchemaFailed(_) => true,
            } {
                return Err(TestCaseError::ValidationFailed(failure.clone()));
            }
            return Ok(());
        }

        match &self.body {
            ValidationBody::Output(body) => {
                let expectations = if self.config.interpolated == Some(true) {
                    body.expectations
                        .iter()
                        .map(|e| {
                            crate::interpolation::interpolate_expectation(e, &output.captured_env)
                        })
                        .collect::<anyhow::Result<Vec<_>>>()
                        .map_err(TestCaseError::InternalError)?
                } else {
                    body.expectations.clone()
                };

                let diff_tool = DiffTool::new(expectations);
                let stream = if self.config.output_stream == Some(OutputStreamControl::Stderr) {
                    &output.stderr
                } else {
                    &output.stdout
                };
                let diff = diff_tool
                    .diff(stream.into())
                    .map_err(TestCaseError::InternalError)?;
                if diff.has_differences() {
                    Err(TestCaseError::ValidationFailed(
                        ValidationFailure::MalformedOutput(diff),
                    ))
                } else {
                    Ok(())
                }
            }
            ValidationBody::JsonSchema(body) => self.validate_json_schema(body, output),
            ValidationBody::Interactive(_) => {
                // Interactive results are pre-computed; reaching here with
                // validation_result == None means the testcase passed.
                Ok(())
            }
        }
    }

    /// Validate command output against a JSON Schema.
    fn validate_json_schema(&self, body: &JsonSchemaBody, output: &Output) -> Result<()> {
        let stream = if self.config.output_stream == Some(OutputStreamControl::Stderr) {
            &output.stderr
        } else {
            &output.stdout
        };

        let rendered = self
            .render_output(stream.into())
            .map_err(TestCaseError::InternalError)?;
        let output_str = String::from_utf8_lossy(&rendered).to_string();

        // Parse schema source as YAML -> serde_json::Value
        let schema_value: serde_json::Value =
            serde_yaml::from_str(&body.schema_source).map_err(|e| {
                TestCaseError::ValidationFailed(ValidationFailure::JsonSchemaFailed(
                    JsonSchemaFailure {
                        kind: JsonSchemaFailureKind::InvalidSchema,
                        errors: vec![format!("failed to parse schema: {}", e)],
                        output: output_str.clone(),
                        schema_source: body.schema_source.clone(),
                    },
                ))
            })?;

        // Without a `$schema`, a schema is Draft 7, which asserts `format`
        let options = match Draft::Draft7.detect(&schema_value) {
            Draft::Unknown => jsonschema::options(),
            draft => jsonschema::options().with_draft(draft),
        };
        let compiled = options.build(&schema_value).map_err(|e| {
            TestCaseError::ValidationFailed(ValidationFailure::JsonSchemaFailed(
                JsonSchemaFailure {
                    kind: JsonSchemaFailureKind::InvalidSchema,
                    errors: vec![format!("invalid JSON Schema: {}", e)],
                    output: output_str.clone(),
                    schema_source: body.schema_source.clone(),
                },
            ))
        })?;

        // Parse command output as JSON
        let output_value: serde_json::Value =
            serde_json::from_str(output_str.trim()).map_err(|e| {
                TestCaseError::ValidationFailed(ValidationFailure::JsonSchemaFailed(
                    JsonSchemaFailure {
                        kind: JsonSchemaFailureKind::InvalidJson,
                        errors: vec![format!("command output is not valid JSON: {}", e)],
                        output: output_str.clone(),
                        schema_source: body.schema_source.clone(),
                    },
                ))
            })?;

        // Validate output against schema
        match compiled.validate(&output_value) {
            Ok(()) => Ok(()),
            Err(_) => {
                let errors: Vec<String> = compiled
                    .iter_errors(&output_value)
                    .map(|e| e.to_string())
                    .collect();
                Err(TestCaseError::ValidationFailed(
                    ValidationFailure::JsonSchemaFailed(JsonSchemaFailure {
                        kind: JsonSchemaFailureKind::ValidationErrors,
                        errors,
                        output: output_str,
                        schema_source: body.schema_source.clone(),
                    }),
                ))
            }
        }
    }

    /// Returns the output expectations for this test case.
    /// Returns an empty slice for interactive-mode test cases.
    pub fn expectations(&self) -> &[Expectation] {
        match &self.body {
            ValidationBody::Output(body) => &body.expectations,
            ValidationBody::JsonSchema(_) => &[],
            ValidationBody::Interactive(_) => &[],
        }
    }

    /// Returns output with configured transformations applied:
    /// - Remove CRLF?
    /// - Strip ANSI escaping?
    pub fn render_output<'a>(&self, output: &'a [u8]) -> anyhow::Result<Cow<'a, [u8]>> {
        let processed_output = if self.config.keep_crlf != Some(true) {
            replace_crlf(output)
        } else {
            Cow::Borrowed(output)
        };

        if self.config.strip_ansi_escaping == Some(true) {
            Ok(Cow::Owned(strip_colors_bytes(&processed_output)))
        } else {
            Ok(processed_output)
        }
    }

    #[cfg(test)]
    pub fn from_expression(expression: &str) -> Self {
        Self {
            title: "Test".into(),
            shell_expression: expression.into(),
            ..Default::default()
        }
    }

    #[cfg(test)]
    pub fn from_expression_timed(expression: &str, timeout: Option<Duration>) -> Self {
        Self {
            title: "Test".into(),
            shell_expression: expression.into(),
            config: TestCaseConfig {
                timeout,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    pub(crate) fn shell_expression_lines(&self) -> usize {
        self.shell_expression.matches('\n').count() + 1
    }

    pub(crate) fn expectations_lines(&self) -> usize {
        self.expectations().len()
    }
}

impl Display for TestCase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let map = json!({
            "title": self.title.clone(),
            "shell_expression": self.shell_expression.clone(),
            "expectations": self.expectations()
                .iter()
                .map(|e| Value::String(e.to_expression_string(&Default::default())))
                .collect::<Vec<_>>(),
            "exit_code": self.exit_code.unwrap_or(0),
            "line_number": self.line_number,
            "config": &self.config,
        });
        let out = serde_json::to_string(&map).map_err(|_| std::fmt::Error)?;
        write!(f, "{}", out)
    }
}

fn serialize_always_as_value<S>(x: &Option<i32>, s: S) -> std::result::Result<S::Ok, S::Error>
where
    S: Serializer,
{
    s.serialize_i32(x.unwrap_or(0))
}

/// An error that occurs when the actual output of an execution does not
/// match with the expectations.
///
/// There are four causes why an error can be raised:
/// 1) MalformedOutput: A line of output does not match the expected content or form
/// 2) UnexpectedOutput: There are more lines of output than there are
///    expectations to validate the output. Hence the additional output is
///    unexpected.
/// 3) InsufficientOutput: There are more expectation than there is output. That
///    means some of the expectations could never be applied and must be
///    considered failed (assuming they are non-optional)
/// 4) InternalError: An error occurred during processing, e.g. invalid UTF8
#[derive(Debug)]
pub enum TestCaseError {
    /// The validation of the expectation for the given line failed (invalid input)
    /// or an interactive directive failed during execution.
    ValidationFailed(ValidationFailure),

    /// An execution ends in an unexpected exit code
    InvalidExitCode { actual: i32, expected: i32 },

    /// Delegated internal errors, e.g. relating to decoding
    InternalError(anyhow::Error),

    /// Test case timed out
    Timeout,

    /// Whether this test was skipped intentionally
    Skipped,
}

impl PartialEq for TestCaseError {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::ValidationFailed(l0), Self::ValidationFailed(r0)) => l0 == r0,
            (
                Self::InvalidExitCode {
                    actual: l_actual,
                    expected: l_expected,
                },
                Self::InvalidExitCode {
                    actual: r_actual,
                    expected: r_expected,
                },
            ) => l_actual == r_actual && l_expected == r_expected,
            (Self::InternalError(l0), Self::InternalError(r0)) => l0.to_string() == r0.to_string(),
            (_, _) => false,
        }
    }
}

impl Serialize for TestCaseError {
    fn serialize<S>(&self, serializer: S) -> anyhow::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        match self {
            Self::ValidationFailed(failure) => failure.serialize(serializer),
            Self::InvalidExitCode { actual, expected } => {
                let mut variant = serializer.serialize_map(Some(3))?;
                variant.serialize_entry("kind", "invalid_exit_code")?;
                variant.serialize_entry("actual", actual)?;
                variant.serialize_entry("expected", expected)?;
                variant.end()
            }
            Self::InternalError(err) => {
                let mut variant = serializer.serialize_map(Some(2))?;
                variant.serialize_entry("kind", "internal_error")?;
                variant.serialize_entry("error", &format!("{}", err))?;
                variant.end()
            }
            Self::Timeout => {
                let mut variant = serializer.serialize_map(Some(1))?;
                variant.serialize_entry("kind", "timeout")?;
                variant.end()
            }
            Self::Skipped => {
                let mut variant = serializer.serialize_map(Some(1))?;
                variant.serialize_entry("kind", "skipped")?;
                variant.end()
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::TestCase;
    use super::TestCaseError;
    use crate::config::TestCaseConfig;
    use crate::config::TestMode;
    use crate::diff::Diff;
    use crate::diff::DiffLine;
    use crate::lossy_string;
    use crate::output::Output;
    use crate::test_expectation;
    use crate::validation::JsonSchemaBody;
    use crate::validation::JsonSchemaFailureKind;
    use crate::validation::OutputBody;
    use crate::validation::ValidationBody;
    use crate::validation::ValidationFailure;

    #[test]
    fn test_validate_succeeds_on_valid() {
        let testcase = TestCase {
            title: "an testcase".to_string(),
            shell_expression: "a command".to_string(),
            body: ValidationBody::Output(OutputBody {
                expectations: vec![test_expectation!("no-eol", "the stdout")],
            }),
            exit_code: Some(123),
            line_number: 234,
            ..Default::default()
        };
        testcase
            .validate(&("the stdout", "the stderr", Some(123)).into())
            .expect("no error");
    }

    #[test]
    fn test_validate_fails_on_invalid_exit_code() {
        let testcase = TestCase {
            title: "an testcase".to_string(),
            shell_expression: "a command".to_string(),
            body: ValidationBody::Output(OutputBody {
                expectations: vec![test_expectation!("no-eol", "the stdout", false, false)],
            }),
            exit_code: Some(234),
            line_number: 123,
            ..Default::default()
        };
        let asserted_output = ("the stdout", "the stderr", Some(123)).into();
        let result = testcase.validate(&asserted_output);
        match result {
            Ok(_) => panic!("assertion should have failed"),
            Err(err) => match err {
                TestCaseError::InvalidExitCode { actual, expected } => {
                    assert_eq!(
                        asserted_output.exit_code.as_code(),
                        actual,
                        "asserted output is delegated"
                    );
                    assert_eq!(234, expected, "expected exit code is delegated");
                }
                _ => panic!("unexpected error: {:?}", err),
            },
        }
    }

    #[test]
    fn test_validate_fails_on_malformed_output() {
        let expectations = vec![test_expectation!(
            "no-eol",
            "something not matching",
            false,
            false
        )];
        let testcase = TestCase {
            title: "an testcase".to_string(),
            shell_expression: "a command".to_string(),
            body: ValidationBody::Output(OutputBody {
                expectations: expectations.clone(),
            }),
            exit_code: Some(123),
            line_number: 234,
            ..Default::default()
        };
        let asserted_output = ("the stdout", "the stderr", Some(123)).into();
        let result = testcase.validate(&asserted_output);
        match result {
            Ok(_) => panic!("assertion should have failed"),
            Err(err) => {
                assert_eq!(
                    TestCaseError::ValidationFailed(ValidationFailure::MalformedOutput(Diff::new(
                        vec![
                            DiffLine::UnmatchedExpectation {
                                index: 0,
                                expectation: expectations[0].clone()
                            },
                            DiffLine::UnexpectedLines {
                                lines: vec![(0, b"the stdout".to_vec())]
                            },
                        ]
                    ))),
                    err,
                    "expected exit code is delegated"
                );
            }
        }
    }

    #[test]
    fn test_render_output_crlf_support() {
        let tests = &[
            (false, "foo", "foo"),
            (true, "foo", "foo"),
            (false, "foo\nbar\nbaz", "foo\nbar\nbaz"),
            (true, "foo\nbar\nbaz", "foo\nbar\nbaz"),
            (false, "foo\r\nbar\r\nbaz", "foo\nbar\nbaz"),
            (true, "foo\r\nbar\r\nbaz", "foo\r\nbar\r\nbaz"),
        ];
        for (crlf_support, from, expect) in tests {
            let tc = TestCase {
                title: "an testcase".to_string(),
                shell_expression: "a command".to_string(),
                body: ValidationBody::Output(OutputBody {
                    expectations: vec![test_expectation!("no-eol", "the stdout")],
                }),
                exit_code: Some(123),
                line_number: 234,
                config: TestCaseConfig {
                    keep_crlf: Some(*crlf_support),
                    ..Default::default()
                },
                ..Default::default()
            };
            let output = tc
                .render_output(from.as_bytes())
                .expect("rendering should succeed");
            assert_eq!(
                *expect,
                lossy_string!(&output),
                "from {} (crlf = {})",
                *from,
                *crlf_support
            );
        }
    }

    #[test]
    fn test_render_output_strip_ansi_escaping() {
        let tests = &[
            (false, "foo", "foo"),
            (true, "foo", "foo"),
            (false, "foo\nbar\nbaz", "foo\nbar\nbaz"),
            (true, "foo\nbar\nbaz", "foo\nbar\nbaz"),
            (
                false,
                "foo\n\x1b[1mbar\x1b[0m\nbaz",
                "foo\n\x1b[1mbar\x1b[0m\nbaz",
            ),
            (true, "foo\n\x1b[1mbar\x1b[0m\nbaz", "foo\nbar\nbaz"),
        ];
        for (strip_ansi_escaping, from, expect) in tests {
            let tc = TestCase {
                title: "an testcase".to_string(),
                shell_expression: "a command".to_string(),
                body: ValidationBody::Output(OutputBody {
                    expectations: vec![test_expectation!("no-eol", "the stdout")],
                }),
                exit_code: Some(123),
                line_number: 234,
                config: TestCaseConfig {
                    strip_ansi_escaping: Some(*strip_ansi_escaping),
                    ..Default::default()
                },
                ..Default::default()
            };
            let output = tc
                .render_output(from.as_bytes())
                .expect("rendering should succeed");
            assert_eq!(
                *expect,
                lossy_string!(&output),
                "from {} (strip = {})",
                *from,
                *strip_ansi_escaping
            );
        }
    }

    #[test]
    fn test_validate_with_interpolated_expectations() {
        let testcase = TestCase {
            title: "interpolated test".to_string(),
            shell_expression: "echo Hello world".to_string(),
            body: ValidationBody::Output(OutputBody {
                expectations: vec![test_expectation!("equal", "Hello $FOOBAR")],
            }),
            exit_code: Some(0),
            line_number: 1,
            config: TestCaseConfig {
                interpolated: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut output: Output = ("Hello world\n", "").into();
        output.captured_env =
            std::collections::BTreeMap::from([("FOOBAR".to_string(), "world".to_string())]);
        testcase
            .validate(&output)
            .expect("interpolated expectation should match");
    }

    #[test]
    fn test_validate_interpolated_no_match() {
        let testcase = TestCase {
            title: "interpolated mismatch".to_string(),
            shell_expression: "echo Hello other".to_string(),
            body: ValidationBody::Output(OutputBody {
                expectations: vec![test_expectation!("equal", "Hello $FOOBAR")],
            }),
            exit_code: Some(0),
            line_number: 1,
            config: TestCaseConfig {
                interpolated: Some(true),
                ..Default::default()
            },
            ..Default::default()
        };
        let mut output: Output = ("Hello other\n", "").into();
        output.captured_env =
            std::collections::BTreeMap::from([("FOOBAR".to_string(), "world".to_string())]);
        match testcase.validate(&output) {
            Err(TestCaseError::ValidationFailed(ValidationFailure::MalformedOutput(_))) => {}
            other => panic!("expected MalformedOutput, got {:?}", other),
        }
    }

    #[test]
    fn test_validate_interpolated_disabled() {
        let testcase = TestCase {
            title: "not interpolated".to_string(),
            shell_expression: "echo literal".to_string(),
            body: ValidationBody::Output(OutputBody {
                expectations: vec![test_expectation!("equal", "Hello $FOOBAR")],
            }),
            exit_code: Some(0),
            line_number: 1,
            config: TestCaseConfig::default(),
            ..Default::default()
        };
        // With interpolation disabled, `$FOOBAR` is matched literally
        let mut output: Output = ("Hello $FOOBAR\n", "").into();
        output.captured_env =
            std::collections::BTreeMap::from([("FOOBAR".to_string(), "world".to_string())]);
        testcase
            .validate(&output)
            .expect("literal match should succeed when interpolation is disabled");
    }

    fn json_schema_testcase(schema_source: &str) -> TestCase {
        TestCase {
            title: "json schema test".to_string(),
            shell_expression: "echo json".to_string(),
            body: ValidationBody::JsonSchema(JsonSchemaBody {
                schema_source: schema_source.to_string(),
            }),
            exit_code: Some(0),
            line_number: 1,
            config: TestCaseConfig {
                mode: Some(TestMode::JsonSchema),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn test_validate_json_schema_valid() {
        let schema = r#"
type: object
properties:
  foo:
    type: string
  other:
    type: integer
required:
- foo
- other
"#;
        let testcase = json_schema_testcase(schema);
        let output: Output = ("{\"foo\": \"bar\", \"other\": 123}\n", "").into();
        testcase
            .validate(&output)
            .expect("valid JSON matching schema should pass");
    }

    #[test]
    fn test_validate_json_schema_validation_errors() {
        let schema = r#"
type: object
properties:
  foo:
    type: string
  other:
    type: integer
required:
- foo
- other
"#;
        // missing required field "other"
        let testcase = json_schema_testcase(schema);
        let output: Output = ("{\"foo\": \"bar\"}\n", "").into();
        match testcase.validate(&output) {
            Err(TestCaseError::ValidationFailed(ValidationFailure::JsonSchemaFailed(f))) => {
                assert_eq!(
                    f.kind,
                    JsonSchemaFailureKind::ValidationErrors,
                    "should be validation errors"
                );
                assert!(!f.errors.is_empty(), "should have at least one error");
            }
            other => panic!(
                "expected JsonSchemaFailed(ValidationErrors), got {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_validate_json_schema_without_schema_uri_asserts_format() {
        let testcase = json_schema_testcase("type: string\nformat: email\n");
        let output: Output = ("\"not an email\"\n", "").into();
        match testcase.validate(&output) {
            Err(TestCaseError::ValidationFailed(ValidationFailure::JsonSchemaFailed(f))) => {
                assert_eq!(
                    f.kind,
                    JsonSchemaFailureKind::ValidationErrors,
                    "a schema without `$schema` is Draft 7, which asserts `format`"
                );
            }
            other => panic!(
                "expected JsonSchemaFailed(ValidationErrors), got {:?}",
                other
            ),
        }
    }

    #[test]
    fn test_validate_json_schema_draft_2020_12_annotates_format() {
        let schema = r#"
"$schema": https://json-schema.org/draft/2020-12/schema
type: string
format: email
"#;
        let testcase = json_schema_testcase(schema);
        let output: Output = ("\"not an email\"\n", "").into();
        testcase
            .validate(&output)
            .expect("Draft 2020-12 treats `format` as an annotation, not an assertion");
    }

    #[test]
    fn test_validate_json_schema_invalid_json() {
        let schema = r#"type: object"#;
        let testcase = json_schema_testcase(schema);
        let output: Output = ("not json at all\n", "").into();
        match testcase.validate(&output) {
            Err(TestCaseError::ValidationFailed(ValidationFailure::JsonSchemaFailed(f))) => {
                assert_eq!(
                    f.kind,
                    JsonSchemaFailureKind::InvalidJson,
                    "should be invalid JSON"
                );
            }
            other => panic!("expected JsonSchemaFailed(InvalidJson), got {:?}", other),
        }
    }

    #[test]
    fn test_validate_json_schema_invalid_schema() {
        // Invalid schema: "type" should be a string, not a list
        let schema = "type:\n  - not\n  - valid\n  - schema: [";
        let testcase = json_schema_testcase(schema);
        let output: Output = ("{\"foo\": \"bar\"}\n", "").into();
        match testcase.validate(&output) {
            Err(TestCaseError::ValidationFailed(ValidationFailure::JsonSchemaFailed(f))) => {
                assert_eq!(
                    f.kind,
                    JsonSchemaFailureKind::InvalidSchema,
                    "should be invalid schema"
                );
            }
            other => panic!("expected JsonSchemaFailed(InvalidSchema), got {:?}", other),
        }
    }

    #[test]
    fn test_validate_json_schema_yaml_with_document_start() {
        // Schema with --- YAML document start marker
        let schema = r#"---
type: object
properties:
  name:
    type: string
required:
- name
"#;
        let testcase = json_schema_testcase(schema);
        let output: Output = ("{\"name\": \"test\"}\n", "").into();
        testcase
            .validate(&output)
            .expect("YAML schema with --- prefix should parse correctly");
    }
}
