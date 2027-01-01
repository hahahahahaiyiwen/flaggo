//! One trusted local Python process per attempt. Only the host owns the SQL reader.
use crate::{Interpreter, PythonRuntime, local::PythonConfig};
use async_trait::async_trait;
use flaggo_analysis_agent::adaptive::ScopedSql;
use flaggo_analysis_domain::AnalysisError;
use serde_json::{Value, json};
use std::process::Stdio;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    process::{Child, ChildStdout, Command},
};

impl PythonRuntime for PythonConfig {
    fn interpreter(&self) -> Box<dyn Interpreter> {
        Box::new(LocalInterpreter {
            config: self.clone(),
            process: None,
        })
    }
}

struct LocalInterpreter {
    config: PythonConfig,
    process: Option<(Child, BufReader<ChildStdout>, tempfile::TempDir)>,
}

fn failure(error: impl std::fmt::Display) -> AnalysisError {
    AnalysisError::Agent(format!("Python cell: {error}"))
}

#[async_trait]
impl Interpreter for LocalInterpreter {
    async fn run(&mut self, code: &str, sql: &dyn ScopedSql) -> Result<Value, AnalysisError> {
        let (mut child, mut output, directory) = match self.process.take() {
            Some(process) => process,
            None => {
                let directory = tempfile::tempdir().map_err(failure)?;
                let mut command = Command::new(&self.config.executable);
                command.current_dir(directory.path()).env_clear();
                for key in [
                    "PATH",
                    "SystemRoot",
                    "WINDIR",
                    "TEMP",
                    "TMP",
                    "TMPDIR",
                    "LANG",
                ] {
                    if let Some(value) = std::env::var_os(key) {
                        command.env(key, value);
                    }
                }
                let mut child = command
                    .args([
                        "-I",
                        "-X",
                        "utf8",
                        "-u",
                        "-c",
                        include_str!("interpreter.py"),
                    ])
                    .arg(flaggo_evidence_store::PYTHON_EVIDENCE_DECODER)
                    .arg(self.config.max_output_bytes.to_string())
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .kill_on_drop(true)
                    .spawn()
                    .map_err(failure)?;
                let output = child
                    .stdout
                    .take()
                    .ok_or_else(|| failure("missing output"))?;
                (child, BufReader::new(output), directory)
            }
        };
        let input = child
            .stdin
            .as_mut()
            .ok_or_else(|| failure("missing input"))?;
        let mut message = json!({"code":code});
        let result = tokio::time::timeout(self.config.timeout, async {
            loop {
                input
                    .write_all(format!("{message}\n").as_bytes())
                    .await
                    .map_err(failure)?;
                let mut line = String::new();
                let limit = (self.config.max_output_bytes as u64)
                    .saturating_mul(6)
                    .saturating_add(65536);
                (&mut output)
                    .take(limit)
                    .read_line(&mut line)
                    .await
                    .map_err(failure)?;
                if !line.ends_with('\n') {
                    return Err(failure("incomplete or oversized reply"));
                }
                let reply: Value = serde_json::from_str(&line).map_err(failure)?;
                if let Some(query) = reply["sql"].as_str() {
                    message = match sql.query(query).await {
                        Ok(result) => json!({"result":result}),
                        Err(_) => json!({"error":"scoped query failed"}),
                    };
                } else {
                    return reply
                        .get("result")
                        .cloned()
                        .ok_or_else(|| failure("missing result"));
                }
            }
        })
        .await
        .map_err(|_| failure("timeout"))??;
        self.process = Some((child, output, directory));
        Ok(result)
    }
}
