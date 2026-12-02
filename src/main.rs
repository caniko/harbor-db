use std::{collections::BTreeSet, path::PathBuf, process::ExitCode};

use clap::{Args, Parser, Subcommand};
use harbor_db::{
    MigrationError, RunMode, RunOptions,
    audit::{AuditOptions, audit_migrations},
    load_plan, run_plan,
};

#[derive(Debug, Parser)]
#[command(
    name = "harbor-db",
    version,
    about = "Apply and check structured lifecycle-operation plans"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Apply automatic operations, or explicitly selected operator operations.
    Apply(RunArgs),
    /// Run read-only lifecycle-state checks.
    Check(RunArgs),
    /// Repair pending operations: check, apply what is pending, and verify.
    Restore(RunArgs),
    /// Validate a plan without contacting any database.
    Validate(PlanArgs),
    /// Audit SQL migrations against a trusted append-only SHA-384 baseline.
    Audit(AuditArgs),
}

#[derive(Debug, Args)]
struct PlanArgs {
    /// JSON or TOML lifecycle-operation plan.
    #[arg(long)]
    manifest: PathBuf,
}

#[derive(Debug, Args)]
struct RunArgs {
    #[command(flatten)]
    plan: PlanArgs,
    /// Explicit operation identifier. Repeat for multiple operations.
    #[arg(long = "operation")]
    operations: Vec<String>,
    /// Confirm operator-only apply operations.
    #[arg(long)]
    confirm: bool,
    /// In read-only check mode, keep running independent checks after a failure
    /// while marking dependent checks blocked. Rejected in apply/restore mode.
    #[arg(long)]
    keep_going: bool,
}

#[derive(Debug, Args)]
struct AuditArgs {
    /// Directory containing SQL migration files.
    #[arg(long)]
    migrations_dir: PathBuf,
    /// Path to the trusted append-only SHA-384 baseline file.
    #[arg(long)]
    baseline: PathBuf,
    /// Optional path to write `simit.ci-findings.v1` JSON (also honors SIMIT_FINDINGS_OUT).
    #[arg(long)]
    findings_out: Option<PathBuf>,
    /// Check ID recorded in emitted findings.
    #[arg(long)]
    check_id: Option<String>,
    /// Append newly added migrations strictly above baseline head; never
    /// overwrites or deletes existing baseline entries.
    #[arg(long)]
    update_baseline: bool,
}

#[tokio::main]
async fn main() -> ExitCode {
    match run().await {
        Ok(code) => code,
        Err(error) => {
            eprintln!("harbor-db: {error}");
            ExitCode::from(1)
        }
    }
}

async fn run() -> Result<ExitCode, MigrationError> {
    let cli = Cli::parse();
    match cli.command {
        Command::Validate(args) => {
            load_plan(args.manifest).await?;
            println!("database-operation plan is valid");
            Ok(ExitCode::SUCCESS)
        }
        Command::Apply(args) => run_plan_command(args, RunMode::Apply).await,
        Command::Check(args) => run_plan_command(args, RunMode::Check).await,
        Command::Restore(args) => run_plan_command(args, RunMode::Restore).await,
        Command::Audit(args) => run_audit_command(args),
    }
}

fn run_audit_command(args: AuditArgs) -> Result<ExitCode, MigrationError> {
    let report = audit_migrations(&AuditOptions {
        migrations_dir: args.migrations_dir,
        baseline_path: args.baseline,
        append_new_to_baseline: args.update_baseline,
        findings_out: args.findings_out,
        check_id: args.check_id,
    })
    .map_err(|err| MigrationError::InvalidPlan(err.to_string()))?;

    for violation in &report.violations {
        eprintln!(
            "[{}] {}: {}",
            violation.rule, violation.subject, violation.what_broke
        );
    }
    if !report.appended_entries.is_empty() {
        println!(
            "appended {} migration(s) to baseline",
            report.appended_entries.len()
        );
    }
    if report.passed() {
        println!(
            "migration baseline audit passed ({} file(s), {} baseline entries)",
            report.scanned_files, report.baseline_entries
        );
        Ok(ExitCode::SUCCESS)
    } else {
        eprintln!(
            "migration baseline audit failed with {} violation(s)",
            report.violations.len()
        );
        Ok(ExitCode::from(1))
    }
}

async fn run_plan_command(args: RunArgs, mode: RunMode) -> Result<ExitCode, MigrationError> {
    let plan = load_plan(&args.plan.manifest).await?;
    let report = run_plan(
        &plan,
        mode,
        &RunOptions {
            operations: args.operations.into_iter().collect::<BTreeSet<_>>(),
            confirm: args.confirm,
            keep_going: args.keep_going,
        },
    )
    .await?;
    for (operation, status) in &report.operations {
        println!("{operation}: {status}");
    }
    if report.has_failures() {
        Ok(ExitCode::from(1))
    } else if report.is_pending() {
        Ok(ExitCode::from(2))
    } else {
        Ok(ExitCode::SUCCESS)
    }
}
