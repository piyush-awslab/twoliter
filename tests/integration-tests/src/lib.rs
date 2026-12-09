#![cfg(test)]

use rand::Rng;
use reqwest::blocking::Client;
use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};
use tempfile::TempDir;

mod advisory_checker;
mod appinventory;
mod guest_images_helper;
mod imghelper;
mod twoliter_build;
mod twoliter_update;
mod variant_build;

pub const TWOLITER_PATH: &str = env!("CARGO_BIN_FILE_TWOLITER");

pub fn test_projects_dir() -> PathBuf {
    let mut p = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    p.pop();
    p.join("projects")
}

pub fn run_command<I, S, E>(cmd: S, args: I, env: E) -> std::process::Output
where
    I: IntoIterator<Item = S>,
    E: IntoIterator<Item = (S, S)>,
    S: AsRef<OsStr>,
{
    let args: Vec<S> = args.into_iter().collect();

    println!(
        "Executing '{}' with args [{}]",
        cmd.as_ref().to_string_lossy(),
        args.iter()
            .map(|arg| format!("'{}'", arg.as_ref().to_string_lossy()))
            .collect::<Vec<_>>()
            .join(", ")
    );

    let output = Command::new(cmd)
        .args(args)
        .envs(env)
        .output()
        .expect("failed to execute process");

    println!("stdout: {}", String::from_utf8_lossy(&output.stdout));
    println!("stderr: {}", String::from_utf8_lossy(&output.stderr));
    output
}

struct KitRegistry {
    temp_dir: TempDir,
    port: u16,
    container_id: String,
}

impl KitRegistry {
    fn new() -> Self {
        let temp_dir = TempDir::new().expect("failed to create path for oci registry spinup");
        let port = rand::rng().random_range(5111..7111);
        let cert_dir = temp_dir.path().join("certs");
        let cert_file = cert_dir.join("registry.crt");
        std::fs::create_dir_all(&cert_dir).expect("failed to create nginx dir");
        let output = run_command(
            "openssl",
            [
                "req",
                "-x509",
                "-nodes",
                "-days",
                "365",
                "-newkey",
                "rsa:2048",
                "-keyout",
                cert_dir.join("registry.key").to_str().unwrap(),
                "-out",
                cert_file.to_str().unwrap(),
                "-batch",
                "-addext",
                "subjectAltName=DNS:localhost",
                "-addext",
                "basicConstraints=critical,CA:FALSE",
            ],
            [],
        );
        assert!(
            output.status.success(),
            "generate openssl self-signed certificates"
        );
        let certificate = reqwest::Certificate::from_pem(
            &std::fs::read(&cert_file).expect("failed to read registry certificate"),
        )
        .expect("failed to parse registry certificate");
        let client = Client::builder()
            .tls_certs_only([certificate])
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .expect("failed to build registry readiness client");

        let output = run_command(
            "docker",
            [
                "run",
                "-d",
                "--rm",
                "--volume",
                &format!("{}:/auth/certs", cert_dir.display()),
                "-e",
                "REGISTRY_HTTP_RELATIVEURLS=true",
                "-e",
                "REGISTRY_HTTP_ADDR=0.0.0.0:5000",
                "-e",
                "REGISTRY_HTTP_TLS_CERTIFICATE=/auth/certs/registry.crt",
                "-e",
                "REGISTRY_HTTP_TLS_KEY=/auth/certs/registry.key",
                "-p",
                &format!("{port}:5000"),
                "public.ecr.aws/docker/library/registry:2.8.3",
            ],
            [],
        );
        assert!(output.status.success(), "failed to start oci registry");
        let container_id = String::from_utf8(output.stdout).unwrap().trim().to_string();

        let registry = Self {
            temp_dir,
            port,
            container_id,
        };
        registry.wait_until_ready(&client);
        registry
    }

    fn wait_until_ready(&self, client: &Client) {
        let started = Instant::now();
        let deadline = started + Duration::from_secs(10);
        let endpoint = format!("https://localhost:{}/v2/", self.port);
        let mut attempts = 0;
        let mut last_failure = String::from("no request completed");
        while let Some(remaining) = deadline
            .checked_duration_since(Instant::now())
            .filter(|remaining| !remaining.is_zero())
        {
            attempts += 1;
            last_failure = match client
                .get(&endpoint)
                .timeout(remaining.min(Duration::from_secs(1)))
                .send()
            {
                Ok(response) => {
                    if response.status() == reqwest::StatusCode::OK && Instant::now() < deadline {
                        return;
                    }
                    format!("HTTP {}", response.status())
                }
                Err(error) => format!("{error:?}"),
            };
            std::thread::sleep(
                deadline
                    .saturating_duration_since(Instant::now())
                    .min(Duration::from_millis(50)),
            );
        }
        let elapsed = started.elapsed();
        let logs = self.docker(&["logs", "--tail", "50"], Duration::from_secs(1));
        panic!(
            "registry {} was not ready at {endpoint} after {attempts} attempts in {elapsed:?}: \
             {last_failure}; logs: {logs:?}",
            self.container_id
        );
    }

    fn docker(&self, args: &[&str], timeout: Duration) -> Result<String, String> {
        let command = duct::cmd(
            "docker",
            args.iter().copied().chain([self.container_id.as_str()]),
        )
        .stdout_capture()
        .stderr_capture()
        .unchecked()
        .start()
        .map_err(|error| format!("failed to start docker {args:?}: {error}"))?;
        match command.wait_timeout(timeout) {
            Ok(Some(output)) if output.status.success() => Ok(format!(
                "{}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )),
            Ok(Some(output)) => Err(format!(
                "docker {args:?} exited with {}: {}",
                output.status,
                String::from_utf8_lossy(&output.stderr)
            )),
            result => {
                let killed = command.kill();
                let reaped = command.wait_timeout(Duration::from_secs(1));
                Err(format!(
                    "docker {args:?} did not complete within {timeout:?}, wait: {result:?}; \
                     kill: {killed:?}; \
                     bounded reap: {reaped:?}"
                ))
            }
        }
    }

    fn cert_file(&self) -> PathBuf {
        self.temp_dir.path().join("certs/registry.crt")
    }

    fn port(&self) -> u16 {
        self.port
    }
}

impl Drop for KitRegistry {
    fn drop(&mut self) {
        if let Err(error) = self.docker(&["rm", "--force"], Duration::from_secs(30)) {
            let message = format!("failed to remove registry {}: {error}", self.container_id);
            if std::thread::panicking() {
                eprintln!("{message}");
            } else {
                panic!("{message}");
            }
        }
    }
}

#[test]
#[ignore = "requires Docker and OpenSSL"]
fn test_kit_registry_serves_tls() {
    let registry = KitRegistry::new();
    let output = run_command(
        "openssl",
        [
            "s_client",
            "-connect",
            &format!("localhost:{}", registry.port()),
            "-verify_hostname",
            "localhost",
            "-verify_return_error",
            "-CAfile",
            registry.cert_file().to_str().unwrap(),
            "-brief",
        ],
        [],
    );
    assert!(
        output.status.success(),
        "registry TLS verification failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
}
