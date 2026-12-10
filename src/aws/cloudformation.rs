use std::{
    collections::{HashMap, HashSet},
    fs,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    time::Duration,
};

use crate::{
    define_cli_error, define_cli_user_error, s3_create_bucket_if_not_exists, s3_upload_dir,
    unattended, user_input::exclusive_flag, CliError, CriticalError, IOError, NotifyKind, Printer,
};
use aws_sdk_cloudformation::{
    client::Waiters,
    error::SdkError,
    operation::{
        describe_change_set::{DescribeChangeSetError, DescribeChangeSetOutput},
        describe_stacks::DescribeStacksError,
        update_stack::UpdateStackError,
    },
    types::{Capability, ChangeAction, ChangeSetStatus, ExecutionStatus, Parameter, Replacement},
    Client,
};
use aws_smithy_runtime_api::client::waiters::{error::WaiterError, FinalPoll};
use clap::Args;
use serde::{de::IgnoredAny, Deserialize};
use tempfile::tempdir;

use super::{helpers::ContentDigest, shared_config::aws_config_from_profile};

// Definitions.
// ----------------------------------------------------------------------------

define_cli_error!(CloudFormationError, "Error running CloudFormation command.");
define_cli_error!(
    CloudFormationStackNotFound,
    "The CloudFormation stack '{stack_name}' does not exist in region '{region}'.",
    { stack_name: &str, region: &str }
);
define_cli_error!(
    CloudFormationOutputMissing,
    "The CloudFormation stack '{stack_name}' does not have required outputs {missing_output:?}.",
    { stack_name: &str, missing_output: HashSet<String> }
);
define_cli_error!(
    CloudFormationDeploymentFailed,
    "Failed to deploy CloudFormation stack '{stack_name}'.",
    { stack_name: &str }
);
define_cli_error!(
    TemplateUnreadable,
    "Failed to read the template '{path}'.",
    { path: &str }
);
define_cli_user_error!(
    NestedTemplateInvalid,
    "The template '{template}' cannot nest '{url}': {reason}.",
    { template: &str, url: &str, reason: &str }
);
define_cli_user_error!(
    ChangeSetNotExecutable,
    "Change set '{change_set}' of stack '{stack_name}' cannot be executed: {reason}.",
    { change_set: &str, stack_name: &str, reason: &str }
);
define_cli_user_error!(
    ChangeSetDeleted,
    "Change set '{change_set}' was deleted, so stack '{stack_name}' was not updated.",
    { change_set: &str, stack_name: &str }
);
define_cli_error!(
    ChangeSetExecutionFailed,
    "Change set '{change_set}' of stack '{stack_name}' ended as {status}: {reason}.",
    { change_set: &str, stack_name: &str, status: &str, reason: &str }
);

const DEPLOY_WAIT_TIMEOUT: Duration = Duration::from_secs(30 * 60); // 30 minutes

/// How often a change set is looked at while it waits to be executed.
const CHANGE_SET_POLL_INTERVAL: Duration = Duration::from_secs(5);

/// Key prefix of the uploaded templates.
const TEMPLATE_PREFIX: &str = "config";

/// The root template parameter that receives the bucket's name, named in
/// `StackDeployment::bucket`.
const DEPLOY_BUCKET_PARAMETER: &str = "DeployBucket";

/// A CloudFormation stack deployed from a local directory of templates.
pub struct StackDeployment<'a> {
    /// The stack, created by its first deployment.
    pub stack_name: &'a str,
    /// Region of the stack and of `bucket`.
    pub region: &'a str,
    /// Bucket the templates are uploaded to, created if it does not exist.
    /// A root template that declares a `DeployBucket` parameter receives its
    /// name there.
    pub bucket: &'a str,
    /// Directory of YAML templates. A template nests another (a stack or a
    /// stack set) by giving the other's path, relative to itself, on the
    /// `TemplateURL` line: `TemplateURL: ecs/tasks.yaml`.
    ///
    /// The root template and the templates it nests are each uploaded under
    /// a key taken from their content, and each such path is replaced with
    /// the URL of the nested template's upload. A template's URL therefore
    /// changes exactly when it or a template it nests changes. A stack set
    /// needs that: it reads its template again only when one of its own
    /// properties changes.
    pub template_dir: &'a Path,
    /// Path of the root template inside `template_dir`.
    pub entrypoint: &'a str,
    /// Parameters of the root template, other than `DeployBucket`.
    pub parameters: HashMap<String, String>,
    /// How an existing stack is updated.
    pub update: &'a StackUpdateArgs,
}

/// The flags that say how a command updates an existing stack, flattened
/// into its arguments. Without either, the update goes through a change set
/// that is reviewed first (`deploy_stack_from_dir`).
#[derive(Args, Debug, Clone, Default)]
pub struct StackUpdateArgs {
    /// Update the stack directly, without a change set to review first.
    #[arg(long, global = true)]
    no_verify: bool,

    /// Execute this change set, which an earlier run of the same command
    /// proposed, and continue after it.
    #[arg(long, global = true, value_name = "NAME")]
    execute_change_set: Option<String>,
}

/// What `deploy_stack_from_dir` did.
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StackDeployed {
    /// The stack is up to date: created, updated, or already unchanged.
    Deployed,
    /// A change set waits for review, and the stack is unchanged. The steps
    /// that need the updated stack are left for the run that executes it.
    Proposed,
}

// Public interface.
// ----------------------------------------------------------------------------

impl StackUpdateArgs {
    /// Whether the stack is updated directly, without a change set.
    pub fn no_verify(&self) -> bool {
        self.no_verify
    }

    fn mode(&self) -> Result<UpdateMode<'_>, CliError> {
        let given = exclusive_flag(
            "--no-verify or --execute-change-set",
            [
                self.no_verify.then_some(UpdateMode::Direct),
                self.execute_change_set.as_deref().map(UpdateMode::Execute),
            ],
        )?;
        Ok(given.unwrap_or(UpdateMode::Propose))
    }
}

pub async fn stack_exists(profile: &str, region: &str, stack_name: &str) -> Result<bool, CliError> {
    let client = Client::new(&aws_config_from_profile(profile, region).await);
    let response = client.describe_stacks().stack_name(stack_name).send().await;
    match response {
        Ok(v) => Ok(!v.stacks.unwrap_or_default().is_empty()),
        Err(SdkError::<DescribeStacksError>::ServiceError(_)) => Ok(false),
        Err(e) => Err(CloudFormationError::with_debug(&e)),
    }
}

pub async fn require_stack_outputs(
    profile: &str,
    region: &str,
    stack_name: &str,
    output_keys: HashSet<String>,
) -> Result<HashMap<String, String>, CliError> {
    let client = Client::new(&aws_config_from_profile(profile, region).await);

    let response = client
        .describe_stacks()
        .stack_name(stack_name)
        .send()
        .await
        .map_err(|e| CloudFormationError::with_debug(&e))?;

    let stack = response
        .stacks
        .unwrap_or_default()
        .into_iter()
        .next()
        .ok_or_else(|| CloudFormationStackNotFound::new(stack_name, region))?;

    let outputs = stack.outputs.unwrap_or_default();
    let outputs_map: std::collections::HashMap<String, String> = outputs
        .into_iter()
        .filter_map(|output| Some((output.output_key?, output.output_value?)))
        .collect();

    let result: HashMap<String, String> = outputs_map
        .into_iter()
        .filter(|(key, _)| output_keys.contains(key))
        .collect();

    if result.len() != output_keys.len() {
        let missing_outputs: HashSet<String> = output_keys
            .difference(&result.keys().cloned().collect())
            .cloned()
            .collect();
        return Err(CloudFormationOutputMissing::new(
            stack_name,
            missing_outputs,
        ));
    }

    Ok(result)
}

pub async fn require_stack_output(
    profile: &str,
    region: &str,
    stack_name: &str,
    output_key: &str,
) -> Result<String, CliError> {
    Ok(require_stack_outputs(
        profile,
        region,
        stack_name,
        HashSet::from([output_key.to_string()]),
    )
    .await?
    .into_values()
    .next()
    .unwrap())
}

/// Uploads the templates and deploys the stack. A new stack is created
/// directly, since a change set cannot create one. An existing stack is
/// updated as `update` says: directly, by executing a change set that an
/// earlier run proposed, or through a new change set. A new change set is
/// printed for review, then
///
/// - with someone at the terminal, this waits until it is executed in the AWS
///   console and the update is complete, or fails once it is deleted there;
/// - in an unattended command (`unattended`), this returns
///   [`StackDeployed::Proposed`] at once, and the run with
///   `--execute-change-set <name>` applies it.
pub async fn deploy_stack_from_dir(
    pr: &Printer,
    profile: &str,
    deployment: StackDeployment<'_>,
) -> Result<StackDeployed, CliError> {
    let StackDeployment {
        stack_name,
        region,
        bucket,
        template_dir,
        entrypoint,
        mut parameters,
        update,
    } = deployment;
    let client = Client::new(&aws_config_from_profile(profile, region).await);
    let propose = match update.mode()? {
        UpdateMode::Execute(change_set) => {
            let change_set = ChangeSet::new(&client, stack_name, change_set);
            change_set.execute(pr).await?;
            return Ok(StackDeployed::Deployed);
        }
        UpdateMode::Direct => false,
        UpdateMode::Propose => true,
    };

    if root_template_declares(&template_dir.join(entrypoint), DEPLOY_BUCKET_PARAMETER)? {
        parameters.insert(DEPLOY_BUCKET_PARAMETER.to_string(), bucket.to_string());
    }
    let packaged =
        tempdir().map_err(|e| CriticalError::with_debug("failed to get temp dir", &e))?;
    let root_key = package_templates(template_dir, entrypoint, packaged.path(), &|key| {
        format!("https://s3.amazonaws.com/{bucket}/{TEMPLATE_PREFIX}/{key}")
    })?;
    s3_create_bucket_if_not_exists(pr, profile, region, bucket).await?;
    s3_upload_dir(
        pr,
        profile,
        region,
        bucket,
        TEMPLATE_PREFIX,
        packaged.path(),
    )
    .await?;

    let stack = PreparedDeployment {
        client: &client,
        stack_name,
        template_url: format!(
            "https://{bucket}.s3.{region}.amazonaws.com/{TEMPLATE_PREFIX}/{root_key}"
        ),
        parameters: parameters
            .into_iter()
            .map(|(key, value)| {
                Parameter::builder()
                    .parameter_key(key)
                    .parameter_value(value)
                    .build()
            })
            .collect(),
    };
    if !stack_exists(profile, region, stack_name).await? {
        pr.info("The stack does not exist yet; creating it directly.");
        stack.create(pr).await?;
        return Ok(StackDeployed::Deployed);
    }
    if !propose {
        stack.update(pr).await?;
        return Ok(StackDeployed::Deployed);
    }
    let Some(change_set) = stack.propose(pr).await? else {
        return Ok(StackDeployed::Deployed);
    };
    if unattended() {
        pr.important(&format!(
            "Nothing is applied yet. To apply change set '{}', run this command again \
             with --execute-change-set {}.",
            change_set.name, change_set.name
        ));
        return Ok(StackDeployed::Proposed);
    }
    change_set.wait_until_executed(pr).await?;
    Ok(StackDeployed::Deployed)
}

// Internal.
// ----------------------------------------------------------------------------

/// A deployment whose template URL and parameters are resolved, sent as a
/// create, a direct update or a change set.
struct PreparedDeployment<'a> {
    client: &'a Client,
    stack_name: &'a str,
    template_url: String,
    parameters: Vec<Parameter>,
}

impl PreparedDeployment<'_> {
    async fn create(&self, pr: &Printer) -> Result<(), CliError> {
        let stack_name = self.stack_name;
        pr.info(&format!(
            "Creating CloudFormation stack '{stack_name}' from '{}'...",
            self.template_url
        ));
        self.client
            .create_stack()
            .stack_name(stack_name)
            .template_url(&self.template_url)
            .capabilities(Capability::CapabilityNamedIam)
            .capabilities(Capability::CapabilityAutoExpand)
            .set_parameters(Some(self.parameters.clone()))
            .send()
            .await
            .map_err(|e| CloudFormationDeploymentFailed::with_debug(stack_name, &e))?;
        pr.info("Deployment initiated. Polling status...");
        self.client
            .wait_until_stack_create_complete()
            .stack_name(stack_name)
            .wait(DEPLOY_WAIT_TIMEOUT)
            .await
            .map_err(|e| CloudFormationDeploymentFailed::with_debug(stack_name, &e))?;
        pr.info("Deployment succeeded.");
        Ok(())
    }

    async fn update(&self, pr: &Printer) -> Result<(), CliError> {
        let stack_name = self.stack_name;
        pr.info(&format!(
            "Updating CloudFormation stack '{stack_name}' from '{}'...",
            self.template_url
        ));
        let update = self
            .client
            .update_stack()
            .stack_name(stack_name)
            .template_url(&self.template_url)
            .capabilities(Capability::CapabilityNamedIam)
            .capabilities(Capability::CapabilityAutoExpand)
            .set_parameters(Some(self.parameters.clone()))
            .send()
            .await;
        match update {
            Ok(_) => {}
            Err(e) if is_no_updates_error(&e) => {
                pr.info("No changes detected; the stack is already up to date.");
                return Ok(());
            }
            Err(e) => return Err(CloudFormationDeploymentFailed::with_debug(stack_name, &e)),
        }
        pr.info("Deployment initiated. Polling status...");
        wait_for_update(self.client, self.stack_name).await?;
        pr.info("Deployment succeeded.");
        Ok(())
    }

    /// Creates a change set and prints what it changes. `None` when it
    /// changes nothing, after deleting it.
    async fn propose(&self, pr: &Printer) -> Result<Option<ChangeSet<'_>>, CliError> {
        let stack_name = self.stack_name;
        pr.info(&format!(
            "Creating CloudFormation changeset for stack '{stack_name}' from '{}'...",
            self.template_url
        ));
        let changeset_name = format!("changeset-{}", chrono::Utc::now().timestamp());
        self.client
            .create_change_set()
            .stack_name(stack_name)
            .change_set_name(&changeset_name)
            .template_url(&self.template_url)
            .capabilities(Capability::CapabilityNamedIam)
            .capabilities(Capability::CapabilityAutoExpand)
            .include_nested_stacks(true)
            .set_parameters(Some(self.parameters.clone()))
            .send()
            .await
            .map_err(|e| CloudFormationDeploymentFailed::with_debug(stack_name, &e))?;
        pr.info("Changeset creation initiated. Polling status...");
        let result = self
            .client
            .wait_until_change_set_create_complete()
            .stack_name(stack_name)
            .change_set_name(&changeset_name)
            .wait(DEPLOY_WAIT_TIMEOUT)
            .await
            .map(FinalPoll::into_result);
        match result {
            Ok(Ok(final_poll)) if final_poll.status() == Some(&ChangeSetStatus::CreateComplete) => {
                let change_set = ChangeSet::new(self.client, stack_name, &changeset_name);
                change_set.print(pr).await?;
                Ok(Some(change_set))
            }
            Err(WaiterError::FailureState(failure_state))
                if failure_state
                    .final_poll()
                    .as_result()
                    .is_ok_and(|final_poll| {
                        final_poll.status() == Some(&ChangeSetStatus::Failed)
                            && final_poll
                                .status_reason()
                                .unwrap_or_default()
                                .contains("didn't contain changes")
                    }) =>
            {
                pr.info("No changes detected. Deleting changeset...");
                self.client
                    .delete_change_set()
                    .change_set_name(&changeset_name)
                    .stack_name(stack_name)
                    .send()
                    .await
                    .map_err(|e| CloudFormationDeploymentFailed::with_debug(stack_name, &e))?;
                pr.info("Changeset deleted.");
                Ok(None)
            }
            e => Err(CloudFormationDeploymentFailed::with_debug(stack_name, &e)),
        }
    }
}

/// How an existing stack is updated (`StackUpdateArgs`).
enum UpdateMode<'a> {
    Direct,
    Propose,
    Execute(&'a str),
}

/// A change set of a stack, by its name.
struct ChangeSet<'a> {
    client: &'a Client,
    stack_name: &'a str,
    name: String,
}

impl<'a> ChangeSet<'a> {
    fn new(client: &'a Client, stack_name: &'a str, name: &str) -> Self {
        ChangeSet {
            client,
            stack_name,
            name: name.to_string(),
        }
    }

    /// Prints each resource the change set adds, modifies or removes, those
    /// of nested stacks indented below their stack, and marks removals and
    /// replacements.
    async fn print(&self, pr: &Printer) -> Result<(), CliError> {
        pr.important(&format!(
            "Changeset '{}' for stack '{}':",
            self.name, self.stack_name
        ));
        let mut lines = Vec::new();
        self.collect_changes(self.name.clone(), 1, &mut lines)
            .await?;
        for line in &lines {
            match line.drops_a_resource() {
                true => pr.warn(&line.to_string()),
                false => pr.info(&line.to_string()),
            }
        }
        pr.info(&format!(
            "Details: aws cloudformation describe-change-set --stack-name {} --change-set-name {}",
            self.stack_name, self.name
        ));
        Ok(())
    }

    /// Appends a line per resource change of `change_set` to `lines`, each
    /// nested stack's changes right after its own line.
    fn collect_changes<'b>(
        &'b self,
        change_set: String,
        depth: usize,
        lines: &'b mut Vec<ResourceChangeLine>,
    ) -> Pin<Box<dyn Future<Output = Result<(), CliError>> + 'b>> {
        Box::pin(async move {
            for change in self.describe_changes(&change_set).await? {
                let Some(resource) = change.resource_change() else {
                    continue;
                };
                lines.push(ResourceChangeLine {
                    depth,
                    action: resource.action().cloned(),
                    logical_id: resource
                        .logical_resource_id()
                        .unwrap_or_default()
                        .to_string(),
                    resource_type: resource.resource_type().unwrap_or_default().to_string(),
                    replacement: resource.replacement().cloned(),
                });
                if let Some(nested) = resource.change_set_id() {
                    self.collect_changes(nested.to_string(), depth + 1, lines)
                        .await?;
                }
            }
            Ok(())
        })
    }

    /// Every change of `change_set`, a name of this stack's or the id (ARN)
    /// of a nested stack's change set, across pages.
    async fn describe_changes(
        &self,
        change_set: &str,
    ) -> Result<Vec<aws_sdk_cloudformation::types::Change>, CliError> {
        let mut changes = Vec::new();
        let mut next_token = None;
        loop {
            // An id names the change set alone; with the root stack's name
            // next to it, a nested stack's change set is not found.
            let by_id = change_set.starts_with("arn:");
            let page = self
                .client
                .describe_change_set()
                .set_stack_name((!by_id).then(|| self.stack_name.to_string()))
                .change_set_name(change_set)
                .set_next_token(next_token)
                .send()
                .await
                .map_err(|e| CloudFormationError::with_debug(&e))?;
            changes.extend(page.changes().iter().cloned());
            next_token = page.next_token().map(str::to_string);
            if next_token.is_none() {
                return Ok(changes);
            }
        }
    }

    /// The change set's current state; `None` once it has been deleted.
    async fn describe(&self) -> Result<Option<DescribeChangeSetOutput>, CliError> {
        match self
            .client
            .describe_change_set()
            .stack_name(self.stack_name)
            .change_set_name(&self.name)
            .send()
            .await
        {
            Ok(output) => Ok(Some(output)),
            Err(e) if is_change_set_not_found(&e) => Ok(None),
            Err(e) => Err(CloudFormationError::with_debug(&e)),
        }
    }

    /// Whether the stack's last update executed this change set. The stack
    /// names it by an id that holds the name: `…:changeSet/<name>/<uuid>`.
    async fn was_executed(&self) -> Result<bool, CliError> {
        let stacks = self
            .client
            .describe_stacks()
            .stack_name(self.stack_name)
            .send()
            .await
            .map_err(|e| CloudFormationError::with_debug(&e))?;
        let marker = format!(":changeSet/{}/", self.name);
        Ok(stacks
            .stacks()
            .first()
            .is_some_and(|stack| stack.change_set_id().is_some_and(|id| id.contains(&marker))))
    }

    /// Executes the change set, which must still be executable, and waits
    /// for the update.
    async fn execute(&self, pr: &Printer) -> Result<(), CliError> {
        let not_executable =
            |reason: &str| ChangeSetNotExecutable::new(&self.name, self.stack_name, reason);
        let Some(state) = self.describe().await? else {
            return Err(not_executable(match self.was_executed().await? {
                true => "it was executed already",
                false => "it does not exist",
            }));
        };
        if state.status() != Some(&ChangeSetStatus::CreateComplete) {
            return Err(not_executable(&format!(
                "its status is {}",
                state
                    .status()
                    .map(ChangeSetStatus::as_str)
                    .unwrap_or("unknown")
            )));
        }
        if state.execution_status() != Some(&ExecutionStatus::Available) {
            return Err(not_executable(&format!(
                "its execution status is {}",
                state
                    .execution_status()
                    .map(ExecutionStatus::as_str)
                    .unwrap_or("unknown")
            )));
        }
        pr.info(&format!("Executing changeset '{}'...", self.name));
        self.client
            .execute_change_set()
            .stack_name(self.stack_name)
            .change_set_name(&self.name)
            .send()
            .await
            .map_err(|e| CloudFormationDeploymentFailed::with_debug(self.stack_name, &e))?;
        pr.info("Polling until update complete...");
        wait_for_update(self.client, self.stack_name).await
    }

    /// Waits until someone executes the change set, then until the update is
    /// complete. Fails once the change set is deleted instead, or can no
    /// longer be executed.
    async fn wait_until_executed(&self, pr: &Printer) -> Result<(), CliError> {
        pr.notify(
            NotifyKind::Attention,
            "Change Set Ready",
            &format!("Review and execute '{}' in the AWS console.", self.name),
        );
        pr.important(&format!(
            "Review changeset '{}' and execute it in the AWS console; this command continues \
             once it runs. Deleting it there stops this command. Ctrl-C stops waiting and keeps \
             the changeset, which --execute-change-set {} applies later.",
            self.name, self.name
        ));
        loop {
            // CloudFormation removes a change set once it executes it.
            let Some(state) = self.describe().await? else {
                match self.was_executed().await? {
                    true => break,
                    false => return Err(ChangeSetDeleted::new(&self.name, self.stack_name)),
                }
            };
            match state.execution_status() {
                Some(ExecutionStatus::ExecuteInProgress | ExecutionStatus::ExecuteComplete) => {
                    break
                }
                Some(status @ (ExecutionStatus::ExecuteFailed | ExecutionStatus::Obsolete)) => {
                    return Err(ChangeSetExecutionFailed::new(
                        &self.name,
                        self.stack_name,
                        status.as_str(),
                        state.status_reason().unwrap_or("no reason given"),
                    ));
                }
                _ => tokio::time::sleep(CHANGE_SET_POLL_INTERVAL).await,
            }
        }
        pr.info("Changeset executed. Polling until update complete...");
        wait_for_update(self.client, self.stack_name).await
    }
}

/// One line of a change set's summary.
struct ResourceChangeLine {
    depth: usize,
    action: Option<ChangeAction>,
    logical_id: String,
    resource_type: String,
    replacement: Option<Replacement>,
}

impl ResourceChangeLine {
    /// Whether the change deletes a resource: by removing it, or by
    /// replacing it with a new one.
    fn drops_a_resource(&self) -> bool {
        self.action == Some(ChangeAction::Remove)
            || matches!(
                self.replacement,
                Some(Replacement::True | Replacement::Conditional)
            )
    }
}

impl std::fmt::Display for ResourceChangeLine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let action = self
            .action
            .as_ref()
            .map(ChangeAction::as_str)
            .unwrap_or("?");
        write!(
            f,
            "{}{action:<8} {} ({})",
            "  ".repeat(self.depth),
            self.logical_id,
            self.resource_type
        )?;
        match self.replacement {
            Some(Replacement::True) => write!(f, ", replaces it"),
            Some(Replacement::Conditional) => write!(f, ", may replace it"),
            _ => Ok(()),
        }
    }
}

async fn wait_for_update(client: &Client, stack_name: &str) -> Result<(), CliError> {
    client
        .wait_until_stack_update_complete()
        .stack_name(stack_name)
        .wait(DEPLOY_WAIT_TIMEOUT)
        .await
        .map(|_| ())
        .map_err(|e| CloudFormationDeploymentFailed::with_debug(stack_name, &e))
}

fn is_change_set_not_found(error: &SdkError<DescribeChangeSetError>) -> bool {
    error
        .as_service_error()
        .is_some_and(DescribeChangeSetError::is_change_set_not_found_exception)
}

/// `UpdateStack` refuses a template and parameters identical to the stack's
/// instead of doing nothing; this is that refusal.
fn is_no_updates_error(error: &SdkError<UpdateStackError>) -> bool {
    error.as_service_error().is_some_and(|e| {
        e.meta()
            .message()
            .is_some_and(|message| message.contains("No updates are to be performed"))
    })
}

/// Whether the template at `path` declares the parameter `name`. The short
/// form of an intrinsic function (`!Sub`) parses as a YAML tag, which
/// `IgnoredAny` accepts.
fn root_template_declares(path: &Path, name: &str) -> Result<bool, CliError> {
    #[derive(Deserialize)]
    struct Template {
        #[serde(rename = "Parameters", default)]
        parameters: HashMap<String, IgnoredAny>,
    }

    let shown = path.display().to_string();
    let content =
        fs::read_to_string(path).map_err(|e| TemplateUnreadable::with_debug(&shown, &e))?;
    let template: Template =
        serde_yaml::from_str(&content).map_err(|e| TemplateUnreadable::with_debug(&shown, &e))?;
    Ok(template.parameters.contains_key(name))
}

// Internal: Packaging.
// ----------------------------------------------------------------------------

/// Writes the template at `entrypoint` in `dir` and every template it nests,
/// directly or through others, to `out`, each at `<digest>/<path>`. In each,
/// the path on a `TemplateURL` line is replaced with `url_of` the nested
/// template's key, before the digest of the template is taken. Returns the
/// key of the root template.
fn package_templates(
    dir: &Path,
    entrypoint: &str,
    out: &Path,
    url_of: &dyn Fn(&str) -> String,
) -> Result<String, CliError> {
    let dir = dir.canonicalize().map_err(|e| IOError::with_debug(&e))?;
    let mut packager = TemplatePackager {
        dir: &dir,
        out,
        url_of,
        keys: HashMap::new(),
        nesting: Vec::new(),
    };
    packager.package(&dir.join(entrypoint))
}

struct TemplatePackager<'a> {
    /// The template directory, canonical, as are the paths below.
    dir: &'a Path,
    out: &'a Path,
    url_of: &'a dyn Fn(&str) -> String,
    /// The key of each template packaged so far.
    keys: HashMap<PathBuf, String>,
    /// The templates being packaged, each nesting the next.
    nesting: Vec<PathBuf>,
}

impl TemplatePackager<'_> {
    /// Packages the template at `path` and those it nests; returns its key.
    fn package(&mut self, path: &Path) -> Result<String, CliError> {
        if let Some(key) = self.keys.get(path) {
            return Ok(key.clone());
        }
        let name = path
            .strip_prefix(self.dir)
            .unwrap_or(path)
            .to_string_lossy()
            .into_owned();
        let text =
            fs::read_to_string(path).map_err(|e| TemplateUnreadable::with_debug(&name, &e))?;
        self.nesting.push(path.to_path_buf());
        let mut packaged = String::with_capacity(text.len());
        for line in text.split_inclusive('\n') {
            let Some((indent, url)) = template_url(line) else {
                packaged.push_str(line);
                continue;
            };
            let nested = self.resolve(path, &name, url)?;
            let key = self.package(&nested)?;
            let ending = &line[line.trim_end_matches(['\r', '\n']).len()..];
            packaged.push_str(&format!(
                "{indent}TemplateURL: {}{ending}",
                (self.url_of)(&key)
            ));
        }
        self.nesting.pop();

        let mut digest = ContentDigest::new();
        digest.add(packaged.as_bytes());
        let key = format!("{}/{name}", digest.finish());
        let target = self.out.join(&key);
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|e| IOError::with_debug(&e))?;
        }
        fs::write(&target, packaged).map_err(|e| IOError::with_debug(&e))?;
        self.keys.insert(path.to_path_buf(), key.clone());
        Ok(key)
    }

    /// The file that `template` nests as `url`. `name` is the template's
    /// path in the directory, for the error.
    fn resolve(&self, template: &Path, name: &str, url: &str) -> Result<PathBuf, CliError> {
        let invalid = |reason: &str| NestedTemplateInvalid::new(name, url, reason);
        let nested = template
            .parent()
            .unwrap_or(self.dir)
            .join(url)
            .canonicalize()
            .ok()
            .filter(|nested| nested.starts_with(self.dir) && nested.is_file())
            .ok_or_else(|| invalid("it is not a file in the template directory"))?;
        if self.nesting.contains(&nested) {
            return Err(invalid("it nests this template in turn"));
        }
        Ok(nested)
    }
}

/// The indentation and the value of a line `TemplateURL: <value>`, the value
/// without its quotes or a trailing comment.
fn template_url(line: &str) -> Option<(&str, &str)> {
    let rest = line.trim_start();
    let indent = &line[..line.len() - rest.len()];
    let value = rest.strip_prefix("TemplateURL:")?;
    let value = value.split(" #").next().unwrap_or_default().trim();
    let unquoted = ['"', '\'']
        .into_iter()
        .find_map(|quote| value.strip_prefix(quote)?.strip_suffix(quote));
    Some((indent, unquoted.unwrap_or(value)))
}

// Tests.
// ----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use clap::Parser;

    use super::*;

    #[derive(Parser)]
    struct Command {
        #[command(subcommand)]
        step: Option<Step>,
        #[command(flatten)]
        update: StackUpdateArgs,
    }

    #[derive(clap::Subcommand)]
    enum Step {
        Infrastructure,
    }

    fn mode_of(line: &[&str]) -> Result<String, CliError> {
        let command = Command::parse_from(line);
        command.update.mode().map(|mode| match mode {
            UpdateMode::Direct => "direct".to_string(),
            UpdateMode::Propose => "propose".to_string(),
            UpdateMode::Execute(name) => format!("execute {name}"),
        })
    }

    fn write(dir: &Path, name: &str, content: &str) {
        let path = dir.join(name);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    #[test]
    fn a_root_template_is_read_for_its_parameters_despite_short_form_functions() {
        let dir = tempfile::tempdir().unwrap();
        let root = [
            "AWSTemplateFormatVersion: '2010-09-09'",
            "Parameters:",
            "  DeployBucket:",
            "    Type: String",
            "Conditions:",
            "  HasBucket: !Not [!Equals [!Ref DeployBucket, \"\"]]",
            "Resources:",
            "  Child:",
            "    Type: AWS::CloudFormation::Stack",
            "    Properties:",
            "      TemplateURL: a.yaml",
            "      Parameters:",
            "        Arn: !GetAtt Role.Arn",
        ];
        write(dir.path(), "root.yaml", &root.join("\n"));
        write(dir.path(), "bare.yaml", "Resources: {}\n");
        let root = dir.path().join("root.yaml");
        assert!(root_template_declares(&root, "DeployBucket").unwrap());
        assert!(!root_template_declares(&root, "Missing").unwrap());
        assert!(!root_template_declares(&dir.path().join("bare.yaml"), "DeployBucket").unwrap());
    }

    /// Packages `files` from `root.yaml`; returns each written file by its
    /// path, with its digest and its content.
    fn package(files: &[(&str, &str)]) -> Result<HashMap<String, (String, String)>, CliError> {
        let dir = tempfile::tempdir().unwrap();
        let out = tempfile::tempdir().unwrap();
        for (name, content) in files {
            write(dir.path(), name, content);
        }
        let root_key = package_templates(dir.path(), "root.yaml", out.path(), &|key| {
            format!("https://bucket/{key}")
        })?;
        let mut written = HashMap::new();
        for entry in walkdir::WalkDir::new(out.path()) {
            let entry = entry.unwrap();
            if entry.file_type().is_file() {
                let key = entry.path().strip_prefix(out.path()).unwrap();
                let key = key.to_string_lossy().into_owned();
                let (digest, name) = key.split_once('/').unwrap();
                let content = fs::read_to_string(entry.path()).unwrap();
                written.insert(name.to_string(), (digest.to_string(), content));
            }
        }
        assert_eq!(root_key, format!("{}/root.yaml", written["root.yaml"].0));
        Ok(written)
    }

    #[test]
    fn nested_templates_are_uploaded_under_their_digest_and_linked_by_url() {
        let root = "Resources:\n  Ecs:\n    Properties:\n      TemplateURL: \"ecs/root.yaml\" # ECS\n  Logs:\n    Properties:\n      TemplateURL: logs.yaml\n";
        let ecs = "Resources:\n  Tasks:\n    Properties:\n      TemplateURL: tasks.yaml\r\n";
        let files = |tasks| {
            package(&[
                ("root.yaml", root),
                ("ecs/root.yaml", ecs),
                ("ecs/tasks.yaml", tasks),
                ("logs.yaml", "Resources: {}\n"),
                ("unused.yaml", "Resources: {}\n"),
            ])
            .unwrap()
        };
        let before = files("Resources: {}\n");
        let mut names: Vec<_> = before.keys().cloned().collect();
        names.sort();
        assert_eq!(
            names,
            ["ecs/root.yaml", "ecs/tasks.yaml", "logs.yaml", "root.yaml"]
        );
        let tasks = &before["ecs/tasks.yaml"].0;
        assert_eq!(
            before["ecs/root.yaml"].1,
            format!("Resources:\n  Tasks:\n    Properties:\n      TemplateURL: https://bucket/{tasks}/ecs/tasks.yaml\r\n")
        );
        assert!(before["root.yaml"].1.contains(&format!(
            "      TemplateURL: https://bucket/{}/ecs/root.yaml\n",
            before["ecs/root.yaml"].0
        )));

        // A change to a nested template changes the keys of the templates
        // above it, and of no other.
        let after = files("Resources: {Topic: {}}\n");
        for (name, changed) in [
            ("ecs/tasks.yaml", true),
            ("ecs/root.yaml", true),
            ("root.yaml", true),
            ("logs.yaml", false),
        ] {
            assert_eq!(before[name].0 != after[name].0, changed, "{name}");
        }
    }

    #[test]
    fn a_template_url_that_is_not_a_path_in_the_directory_is_refused() {
        let nesting = |url: &str| {
            package(&[
                ("root.yaml", &format!("      TemplateURL: {url}\n")),
                ("a.yaml", "      TemplateURL: root.yaml\n"),
            ])
            .unwrap_err()
        };
        for (url, reason) in [
            ("", "not a file"),
            ("missing.yaml", "not a file"),
            ("../root.yaml", "not a file"),
            ("a.yaml", "nests this template in turn"),
        ] {
            let error = nesting(url);
            assert_eq!(error.kind(), crate::CliErrorKind::User, "{url}");
            assert!(
                error.message().contains(reason),
                "{url}: {}",
                error.message()
            );
        }
    }

    #[test]
    fn the_update_flags_choose_how_a_stack_is_updated() {
        assert_eq!(mode_of(&["cmd"]).unwrap(), "propose");
        assert_eq!(
            mode_of(&["cmd", "infrastructure", "--no-verify"]).unwrap(),
            "direct"
        );
        assert_eq!(
            mode_of(&[
                "cmd",
                "--execute-change-set",
                "changeset-1",
                "infrastructure"
            ])
            .unwrap(),
            "execute changeset-1"
        );
    }

    #[test]
    fn both_update_flags_are_refused_wherever_they_stand() {
        let error = mode_of(&[
            "cmd",
            "--no-verify",
            "infrastructure",
            "--execute-change-set",
            "changeset-1",
        ])
        .unwrap_err();
        assert_eq!(error.kind(), crate::CliErrorKind::User);
        assert_eq!(
            error.message(),
            "Pass only one of --no-verify or --execute-change-set."
        );
    }

    fn line(action: ChangeAction, replacement: Option<Replacement>) -> ResourceChangeLine {
        ResourceChangeLine {
            depth: 2,
            action: Some(action),
            logical_id: "Bucket".to_string(),
            resource_type: "AWS::S3::Bucket".to_string(),
            replacement,
        }
    }

    #[test]
    fn a_summary_line_names_the_resource_and_marks_what_it_drops() {
        let added = line(ChangeAction::Add, None);
        assert_eq!(added.to_string(), "    Add      Bucket (AWS::S3::Bucket)");
        assert!(!added.drops_a_resource());

        let modified = line(ChangeAction::Modify, Some(Replacement::False));
        assert!(!modified.drops_a_resource());

        let replaced = line(ChangeAction::Modify, Some(Replacement::True));
        assert_eq!(
            replaced.to_string(),
            "    Modify   Bucket (AWS::S3::Bucket), replaces it"
        );
        assert!(replaced.drops_a_resource());
        assert!(line(ChangeAction::Modify, Some(Replacement::Conditional)).drops_a_resource());
        assert!(line(ChangeAction::Remove, None).drops_a_resource());
    }
}
