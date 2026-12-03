use std::{
    collections::{HashMap, HashSet},
    path::Path,
    time::Duration,
};

use crate::{
    define_cli_error, define_cli_user_error, s3_create_bucket_if_not_exists, s3_upload_dir,
    unattended, CliError, Printer, UNATTENDED_ENV,
};
use aws_sdk_cloudformation::{
    client::Waiters,
    error::SdkError,
    operation::{describe_stacks::DescribeStacksError, update_stack::UpdateStackError},
    types::{Capability, ChangeSetStatus, Parameter},
    Client,
};
use aws_smithy_runtime_api::client::waiters::{error::WaiterError, FinalPoll};

use super::shared_config::aws_config_from_profile;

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
define_cli_user_error!(
    ChangeSetNeedsSomeone,
    "The update of stack '{stack_name}' goes through a change set that someone applies in the AWS console, and this command runs unattended ({switch} is set). Pass --no-verify to update the stack directly.",
    { stack_name: &str, switch: &str }
);

const DEPLOY_WAIT_TIMEOUT: Duration = Duration::from_secs(30 * 60); // 30 minutes

/// Key prefix of the uploaded templates, named in `StackDeployment::bucket`.
const TEMPLATE_PREFIX: &str = "config";

/// A CloudFormation stack deployed from a local directory of templates.
pub struct StackDeployment<'a> {
    /// The stack, created by its first deployment.
    pub stack_name: &'a str,
    /// Region of the stack and of `bucket`.
    pub region: &'a str,
    /// Bucket the templates are uploaded to, created if it does not exist.
    /// The root template receives its name as the `DeployBucket` parameter
    /// and nests the other templates from
    /// `https://s3.amazonaws.com/${DeployBucket}/config/<file>`.
    pub bucket: &'a str,
    /// Directory of templates, uploaded as a whole.
    pub template_dir: &'a Path,
    /// Path of the root template inside `template_dir`.
    pub entrypoint: &'a str,
    /// Parameters of the root template, other than `DeployBucket`.
    pub parameters: HashMap<String, String>,
    /// Update an existing stack directly instead of through a change set
    /// that the user applies in the AWS console. Commands offer it as
    /// `--no-verify`, the flag the error of `require_stack_update_attended`
    /// names.
    pub no_verify: bool,
}

// Public interface.
// ----------------------------------------------------------------------------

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

/// Fails when the deployment would wait for someone to apply its change set
/// (an existing stack, without `no_verify`) in an unattended command.
/// `deploy_stack_from_dir` checks this before it uploads anything; a command
/// that builds for minutes first calls it before the build.
pub async fn require_stack_update_attended(
    profile: &str,
    region: &str,
    stack_name: &str,
    no_verify: bool,
) -> Result<(), CliError> {
    if unattended() && !no_verify && stack_exists(profile, region, stack_name).await? {
        return Err(ChangeSetNeedsSomeone::new(stack_name, UNATTENDED_ENV));
    }
    Ok(())
}

/// Uploads the templates and deploys the stack. A new stack is created
/// directly, since a change set cannot create one; an existing stack is
/// updated through a change set unless `no_verify` is set.
pub async fn deploy_stack_from_dir(
    pr: &Printer,
    profile: &str,
    deployment: StackDeployment<'_>,
) -> Result<(), CliError> {
    let StackDeployment {
        stack_name,
        region,
        bucket,
        template_dir,
        entrypoint,
        mut parameters,
        no_verify,
    } = deployment;

    require_stack_update_attended(profile, region, stack_name, no_verify).await?;
    s3_create_bucket_if_not_exists(pr, profile, region, bucket).await?;
    s3_upload_dir(pr, profile, region, bucket, TEMPLATE_PREFIX, template_dir).await?;
    parameters.insert("DeployBucket".to_string(), bucket.to_string());

    let client = Client::new(&aws_config_from_profile(profile, region).await);
    let stack = PreparedDeployment {
        client: &client,
        stack_name,
        template_url: format!(
            "https://{bucket}.s3.{region}.amazonaws.com/{TEMPLATE_PREFIX}/{entrypoint}"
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
        stack.create(pr).await
    } else if no_verify {
        stack.update(pr).await
    } else {
        stack.update_through_change_set(pr).await
    }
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
        self.wait_for_update().await?;
        pr.info("Deployment succeeded.");
        Ok(())
    }

    async fn update_through_change_set(&self, pr: &Printer) -> Result<(), CliError> {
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
                pr.important(&format!(
                    "Changeset '{changeset_name}' created successfully. Please manually apply it in AWS Console."
                ));
                pr.continue_after_enter(None)?;
                pr.info("Polling until update complete...");
                self.wait_for_update().await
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
                Ok(())
            }
            e => Err(CloudFormationDeploymentFailed::with_debug(stack_name, &e)),
        }
    }

    async fn wait_for_update(&self) -> Result<(), CliError> {
        self.client
            .wait_until_stack_update_complete()
            .stack_name(self.stack_name)
            .wait(DEPLOY_WAIT_TIMEOUT)
            .await
            .map(|_| ())
            .map_err(|e| CloudFormationDeploymentFailed::with_debug(self.stack_name, &e))
    }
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
