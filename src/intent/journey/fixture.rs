use super::{http, Failure, Plan, Report};
use crate::native_test::{read_transport, write_transport};
use crate::stdlib::process::{run_fixture_child, JourneyControl, NativeChildError};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};

pub struct Fixture {
    pub executable: PathBuf,
    pub app: Option<PathBuf>,
    pub interrupted: Box<dyn Fn() -> bool>,
}

pub(in crate::intent) fn run(plan: &Plan, fixture: Option<&Fixture>) -> Report {
    let Some(fixture) = fixture else {
        return Report::failed(plan, Failure::Unsupported);
    };
    let Some(app) = fixture.app.as_ref().and_then(|p| p.canonicalize().ok()) else {
        return Report::failed(plan, Failure::MissingApp);
    };
    if (fixture.interrupted)() {
        return Report::failed(plan, Failure::Interrupted);
    }
    let mut builder = tempfile::Builder::new();
    builder.prefix("ntnt-journey-");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o700));
    }
    let Ok(dir) = builder.tempdir() else {
        return Report::failed(plan, Failure::Startup);
    };
    let result = execute(plan, fixture, &app, dir.path());
    let mut report = result.unwrap_or_else(|reason| Report::failed(plan, reason));
    if dir.close().is_err() {
        report.failure = Some(Failure::Cleanup);
    }
    report
}

fn execute(plan: &Plan, fixture: &Fixture, app: &Path, dir: &Path) -> Result<Report, Failure> {
    let dir = std::path::absolute(dir).map_err(|_| Failure::Startup)?;
    // Keep protocol files outside the app's working directory.
    let cwd = dir.join("work");
    std::fs::create_dir(&cwd).map_err(|_| Failure::Startup)?;
    let request = dir.join("request.json");
    let response = dir.join("response.json");
    let database = dir.join("fixture.sqlite");
    let ready = dir.join("bound");
    write_transport(&request, &(app, plan)).map_err(|_| Failure::Startup)?;
    // This marker only changes the deadline. The endpoint never comes from a
    // file, an app log or a probed port: it travels over run_http_test's channel.
    let startup_timeout = std::cell::Cell::new(false);
    let stop = |elapsed: Duration| {
        startup_timeout.set(elapsed >= Duration::from_secs(10) && !ready.is_file());
        startup_timeout.get() || (fixture.interrupted)()
    };
    let control = JourneyControl {
        database: database.to_str().ok_or(Failure::Startup)?,
        stop: &stop,
    };
    let outcome = run_fixture_child(
        &fixture.executable,
        &cwd,
        &request,
        &response,
        Some(control),
    );
    match outcome {
        Err(NativeChildError::Cleanup(_)) => Err(Failure::Cleanup),
        _ if (fixture.interrupted)() => Err(Failure::Interrupted),
        _ if startup_timeout.get() => Err(Failure::StartupTimeout),
        Err(NativeChildError::Timeout) => {
            let mut report = read_report(&response, plan).map_err(|_| Failure::Timeout)?;
            report.failure = Some(Failure::Timeout);
            Ok(report)
        }
        Err(_) => Err(Failure::ChildExit),
        Ok(()) => read_report(&response, plan),
    }
}

fn read_report(response: &Path, plan: &Plan) -> Result<Report, Failure> {
    let report: Report = read_transport(response).map_err(|_| Failure::InvalidResponse)?;
    if report.steps.len() != plan.steps.len()
        || report.steps.iter().zip(&plan.steps).any(|(result, step)| {
            result.line != step.line
                || result.passed_assertions > step.checks.len()
                || result.failed_assertions > step.checks.len() - result.passed_assertions
                || (result.outcome == super::Outcome::Pass
                    && (result.status.is_none() || result.passed_assertions != step.checks.len()))
        })
    {
        return Err(Failure::InvalidResponse);
    }
    Ok(report)
}

/// Internal CLI transport for trusted local test code, not a sandbox.
pub fn run_child(request: &Path, response: &Path) -> Result<(), String> {
    crate::config::set_default_type_mode(crate::config::TypeMode::Strict);
    let (app, plan): (PathBuf, Plan) = read_transport(request)?;
    let result = crate::source::SourceFile::read(&app)
        .map_err(|_| crate::error::IntentError::runtime_error("Journey source unavailable"))
        .and_then(|source| {
            let parsed = source.parse()?;
            crate::interpreter::Interpreter::run_http_test(&parsed, 0, |addr| {
                if !addr.ip().is_loopback()
                    || addr.port() == 0
                    || std::fs::write(request.with_file_name("bound"), []).is_err()
                {
                    return Report::failed(&plan, Failure::InvalidReadiness);
                }
                let mut report = http::run(&plan, addr);
                // A handler can outlive the client's request deadline. Preserve
                // the completed steps, but never publish success before teardown.
                report.failure = Some(Failure::Teardown);
                if write_transport(response, &report).is_err() {
                    return Report::failed(&plan, Failure::InvalidResponse);
                }
                report.failure = None;
                report
            })
        });
    let report = match result {
        Err(_) => Report::failed(&plan, Failure::Startup),
        Ok((mut report, teardown)) => {
            if teardown.is_err() {
                report.failure = Some(Failure::Teardown);
            }
            report
        }
    };
    write_transport(response, &report)
}
