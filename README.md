# fractic-cli-scaffolding

A toolbox for operator CLIs, the commands that build, deploy and administer
a service from a terminal. It has a `Tty` that runs a command in sections,
prints its status, executes programs and remembers answers, an error type,
prompts and selectors, file helpers, and feature-gated helpers for AWS,
Docker, Flutter, git, images and networking.

## Use

```rust,no_run
use clap::Parser;
use fractic_cli_scaffolding::{ask, define_cli_error, given_or_ask, CliError, IOMode, Tty};

define_cli_error!(VersionUnreadable, "Could not read the VERSION file.");

#[derive(Parser)]
struct Cli {
    /// Message of the tag.
    #[arg(long)]
    message: Option<String>,
}

async fn tag_release(tty: &mut Tty, cli: Cli) -> Result<(), CliError> {
    let message = tty
        .in_init_section(|_, _| async {
            given_or_ask("--message", cli.message, || ask("Tag message"))
        })
        .await?;
    tty.in_exec_section("Tagging the release...", |pr, ex| async {
        let version = std::fs::read_to_string("VERSION")
            .map_err(|e| VersionUnreadable::with_debug(&e))?;
        let version = version.trim();
        ex.execute("git", &["tag", "-m", &message, version], IOMode::StreamOutput)
            .await?;
        pr.info(&format!("Tagged {version}."));
        Ok(())
    })
    .await
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let mut tty = Tty::new("~/.my_cli.yaml".into(), "my_cli").expect("unreadable preferences");
    let result = tag_release(&mut tty, cli).await;
    tty.close(result).await
}
```

`in_init_section` gives its closure the `Printer` and the `UserPreferences`,
for the questions a command asks before it starts working.
`in_exec_section` gives it the `Printer` and the `Executor`, which runs
programs, and ends with `UserCancelled` on Ctrl-C. `Tty::close` waits for the
background processes the executor started and prints the outcome. After an
error it exits with status 1, and after a cancel with 130.

`Tty::new` takes the path of a YAML file that holds the remembered answers
of every CLI that names it, each under its script name.
`UserPreferences::ask_pref` asks a question and offers its last answer as
the default.

`define_cli_error!` declares a failure, which is printed with its cause and
the place that raised it. `define_cli_user_error!` declares what the user
can correct, which is printed without that place. Both take the message's
arguments as `{ name: Type }`, and their `new(..)` and `with_debug(.., &cause)`
return a `CliError`. A user who backs out of a prompt (Esc, Ctrl-C, "no" at
`confirm`) is `UserCancelled`. A `ServerError` of `fractic-server-error`
converts into a `CliError` with `.into()`, and building a failure or a user
error reports it to that crate's error sink.

### Features

Without features the crate has the `Tty`, the errors, the prompts and
selectors, the file helpers and `DeploymentEnv`. The helpers for other
systems are free functions behind these features:

| Feature | Adds |
| --- | --- |
| `aws-base` | Checking an AWS CLI profile and an account ID, and loading the SDK configuration of a profile. Every `aws-<service>` feature enables it. |
| `aws-<service>` | The helpers for one service: `acm`, `autoscaling`, `cloudformation`, `cognito`, `ecr`, `ecs`, `iam`, `lambda`, `logs`, `route53`, `route53domains`, `s3`, `secrets`, `ses`, `ssm`. `aws-lambda` builds functions with cargo-lambda and the SAM CLI. |
| `aws` | Every `aws-<service>` feature. Each one compiles a whole AWS SDK crate, so a CLI that calls few services names those instead. |
| `docker` | Building and tagging images and pushing them to ECR. Enables `aws-ecr`. |
| `flutter` | Flutter builds, installs and integration tests, and Android emulators. |
| `git` | Finding a repository's root, listing its tracked files and cloning it. |
| `image` | Resizing images and processing app screenshots. Needs ImageMagick 7 and libclang at build time. |
| `networking` | SSH, SCP, port forwarding, DNS queries, sockets and the public IP. |

### Unattended commands

A command started with the environment variable `FRACTIC_CLI_UNATTENDED` set
to anything but empty or `0` has nobody to answer it. Every prompt and
selector of this crate then fails at once with a user error instead of
waiting for input, and no notification is raised.

A question that a flag also answers goes through `given_or_ask`, as above.
It takes the flag's value when the flag was passed, and in an unattended
command without it fails with an error that names the flag.
`UserPreferences::given_or_ask_pref` does the same for a question whose last
answer is remembered, and an unattended command takes that answer.

A command that opens a prompt or an interactive program of its own calls
`require_attended` first.

## Status

Beta. The interface is the crate root: every public name is imported as
`fractic_cli_scaffolding::<Name>`. It can still change between versions. It
needs a nightly toolchain, for `async_fn_track_caller`.
