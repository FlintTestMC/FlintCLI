use crate::ShuffledRound;
use anyhow::{Context, Result};
use flint_core::results::{AssertionResult, TestResult};
use flint_core::test_spec::TestSpec;
use flint_core::viz_link::{FailurePayload, failure_url};
use serde_json::json;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DEFAULT_VIZ_URL: &str = "https://flinttestmc.github.io/FlintViz";

pub struct Report {
    pub results: Vec<TestResult>,
    cases: Vec<ReportCase>,
    viz_url: String,
}

struct ReportCase {
    name: String,
    source: PathBuf,
    failure_url: Option<String>,
    round: Option<ShuffledRound>,
}

impl Report {
    pub fn new() -> Self {
        Self {
            results: Vec::new(),
            cases: Vec::new(),
            viz_url: std::env::var("FLINT_VIZ_URL").unwrap_or_else(|_| DEFAULT_VIZ_URL.to_owned()),
        }
    }

    pub fn add(
        &mut self,
        mut result: TestResult,
        spec: &TestSpec,
        source: &Path,
        round: Option<ShuffledRound>,
    ) -> Result<()> {
        let failures: Vec<_> = result
            .assertions
            .iter()
            .filter_map(|assertion| match assertion {
                AssertionResult::Failure(failure) => Some(failure.clone()),
                _ => None,
            })
            .collect();
        let failure_url = if failures.is_empty() {
            None
        } else {
            let payload = FailurePayload::new(
                spec.clone(),
                source.to_str().map(PathBuf::from),
                failures,
                result.total_ticks,
            );
            Some(failure_url(&payload, &self.viz_url).with_context(|| {
                format!("Failed to build FlintViz link for {}", source.display())
            })?)
        };
        self.cases.push(ReportCase {
            name: result.test_name.clone(),
            source: source.to_owned(),
            failure_url,
            round,
        });
        if let Some(round) = round {
            result.test_name = format!("{} [round {}]", result.test_name, round.number);
        }
        self.results.push(result);
        Ok(())
    }

    pub fn write(&self, directory: &Path, elapsed: Duration) -> Result<()> {
        fs::create_dir_all(directory).with_context(|| {
            format!("Failed to create report directory {}", directory.display())
        })?;
        for (filename, contents) in [
            ("flint_summary.json", self.json()?),
            ("flint_report.md", self.markdown(elapsed)),
        ] {
            let path = directory.join(filename);
            fs::write(&path, contents)
                .with_context(|| format!("Failed to write {}", path.display()))?;
        }
        Ok(())
    }

    pub fn failure_links(&self) -> impl Iterator<Item = (&str, &str)> {
        self.results
            .iter()
            .zip(&self.cases)
            .filter_map(|(result, case)| {
                Some((result.test_name.as_str(), case.failure_url.as_deref()?))
            })
    }

    fn json(&self) -> Result<String> {
        let rows: Vec<_> = self
            .results
            .iter()
            .zip(&self.cases)
            .map(|(result, case)| {
                let mut row = json!({
                    "name": case.name,
                    "ids": result.minecraft_ids,
                    "success": result.success && !result.skipped,
                    "source": case.source.to_string_lossy(),
                });
                if let Some(round) = case.round {
                    row["round"] = json!(round.number);
                    row["shuffle_seed"] = json!(round.seed.to_string());
                }
                if let Some(reason) = &result.skip_reason {
                    row["skipped"] = json!(true);
                    row["skip_reason"] = json!(reason);
                }
                if let Some(reason) = &result.failure_reason {
                    row["failure_reason"] = json!(reason);
                }
                if let Some(url) = &case.failure_url {
                    row["failure_url"] = json!(url);
                }
                row
            })
            .collect();
        Ok(serde_json::to_string_pretty(&rows)? + "\n")
    }

    fn markdown(&self, elapsed: Duration) -> String {
        let skipped = self.results.iter().filter(|result| result.skipped).count();
        let failed = self.results.iter().filter(|result| !result.success).count();
        let passed = self.results.len() - failed - skipped;
        let mut markdown = format!(
            "# FlintCLI test report\n\n**{passed} passed · {failed} failed · {skipped} skipped** in {:.2}s\n",
            elapsed.as_secs_f64()
        );
        for (result, case) in self
            .results
            .iter()
            .zip(&self.cases)
            .filter(|(result, _)| !result.success)
        {
            let name = markdown_text(&case.name);
            let source = markdown_text(&case.source.to_string_lossy());
            if let Some(round) = case.round {
                writeln!(
                    markdown,
                    "\n## {name} · Round {}\n\n{source}\n\nShuffle seed `{}`",
                    round.number, round.seed
                )
                .unwrap();
            } else {
                writeln!(markdown, "\n## {name}\n\n{source}").unwrap();
            }
            if let Some(url) = &case.failure_url {
                writeln!(markdown, "\n[Open in FlintViz](<{url}>)").unwrap();
            }
            if let Some(reason) = &result.failure_reason {
                writeln!(markdown, "\n{}", markdown_text(reason)).unwrap();
            }
            markdown.push('\n');
            for assertion in &result.assertions {
                if let AssertionResult::Failure(failure) = assertion {
                    let position = markdown_text(&failure.position().to_string());
                    let expected = markdown_text(&String::from(failure.expected()));
                    let actual = markdown_text(&String::from(failure.actual()));
                    writeln!(
                        markdown,
                        "- Tick {} at {position} — expected {expected}, got {actual}",
                        failure.tick()
                    )
                    .unwrap();
                }
            }
        }
        markdown
    }
}

fn markdown_text(value: &str) -> String {
    let mut escaped = String::new();
    for character in value.chars() {
        match character {
            '\n' | '\r' => escaped.push(' '),
            punctuation if punctuation.is_ascii_punctuation() => {
                escaped.push('\\');
                escaped.push(punctuation);
            }
            _ => escaped.push(character),
        }
    }
    escaped
}
