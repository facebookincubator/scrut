/*
 * Copyright (c) Meta Platforms, Inc. and affiliates.
 *
 * This source code is licensed under the MIT license found in the
 * LICENSE file in the root directory of this source tree.
 */

use anyhow::Result;
use anyhow::bail;

use crate::diff::Diff;
use crate::diff::DiffLine;
use crate::formatln;
use crate::lossy_string;
use crate::newline::BytesNewline;
use crate::newline::SplitLinesByNewline;
use crate::newline::StringNewline;
use crate::outcome::Outcome;
use crate::output::ExitStatus;
use crate::testcase::TestCaseError;
use crate::validation::ValidationFailure;

pub(super) trait OutcomeTestGenerator {
    fn generate_testcase(&self) -> Result<String>;
}

impl Outcome {
    fn generate_testcase_expression(&self) -> String {
        // prepend by command
        let expression_lines = self.testcase.shell_expression.as_bytes();
        let expression_lines = expression_lines.split_at_newline();
        let mut generated = format!("$ {}", lossy_string!(&expression_lines[0].assure_newline()));
        expression_lines.iter().skip(1).for_each(|line| {
            generated.push_str(&format!(
                "> {}",
                lossy_string!(&(&line[..]).assure_newline())
            ))
        });
        generated
    }

    fn generate_testcase_exit_code(&self) -> Option<String> {
        match &self.output.exit_code {
            ExitStatus::Code(code) if *code != 0 => Some(formatln!("[{}]", code)),
            _ => None,
        }
    }

    /// Write the testcase with its existing expectations, which all match
    fn generate_testcase_from_expectations(&self) -> String {
        let mut generated = self.generate_testcase_expression();
        self.testcase.expectations().iter().for_each(|expectation| {
            generated.push_str(&expectation.original_string().assure_newline())
        });
        if let Some(exit_code) = self.generate_testcase_exit_code() {
            generated.push_str(&exit_code)
        }
        generated
    }

    /// Write the testcase from the diff of its expectations and the output:
    /// matching expectations are kept, unexpected output lines are added
    fn generate_testcase_from_diff(&self, diff: &Diff) -> String {
        let mut generated = self.generate_testcase_expression();
        for diff_line in diff.lines.iter() {
            match diff_line {
                DiffLine::MatchedExpectation {
                    index: _,
                    expectation,
                    lines: _,
                } => generated.push_str(&expectation.original_string().assure_newline()),
                DiffLine::UnexpectedLines { lines } => {
                    for (_, line) in lines {
                        let suffix = if line.ends_with(b"\n") {
                            ""
                        } else {
                            " (no-eol)"
                        };
                        let line = formatln!(
                            "{}{}",
                            self.escaping
                                .escaped_expectation((&line[..]).trim_newlines()),
                            suffix
                        );
                        generated.push_str(&line)
                    }
                }
                _ => continue,
            }
        }
        if let Some(exit_code) = self.generate_testcase_exit_code() {
            generated.push_str(&exit_code)
        }
        generated
    }
}

impl OutcomeTestGenerator for Outcome {
    fn generate_testcase(&self) -> Result<String> {
        match &self.result {
            Ok(_) => Ok(self.generate_testcase_from_expectations()),
            Err(err) => match err {
                TestCaseError::ValidationFailed(failure) => match failure {
                    ValidationFailure::MalformedOutput(diff) => {
                        Ok(self.generate_testcase_from_diff(diff))
                    }
                    ValidationFailure::JsonSchemaFailed(_) => {
                        bail!("cannot generate json_schema testcase")
                    }
                    ValidationFailure::InteractiveFailed(_) => {
                        bail!("cannot generate interactive testcase")
                    }
                },
                TestCaseError::InvalidExitCode { .. } => {
                    match self.testcase.validate_output(&self.output) {
                        Ok(()) => Ok(self.generate_testcase_from_expectations()),
                        Err(TestCaseError::ValidationFailed(
                            ValidationFailure::MalformedOutput(diff),
                        )) => Ok(self.generate_testcase_from_diff(&diff)),
                        Err(err) => {
                            bail!("cannot generate testcase with invalid exit code: {:?}", err)
                        }
                    }
                }
                TestCaseError::InternalError(err) => {
                    bail!("cannot generate testcase from internal error: {}", err)
                }
                TestCaseError::Timeout => {
                    bail!("cannot generate timed out testcase")
                }
                TestCaseError::Skipped => {
                    bail!("cannot generate skipped testcase")
                }
            },
        }
    }
}
