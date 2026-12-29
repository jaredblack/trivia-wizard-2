use anyhow::Result;
use aws_config::BehaviorVersion;
use aws_config::meta::region::RegionProviderChain;
use aws_sdk_ec2::Client as Ec2Client;
use aws_sdk_ecs::Client as EcsClient;
use aws_sdk_route53::Client as Route53Client;
use aws_sdk_route53::types::{
    Change, ChangeAction, ChangeBatch, ResourceRecord, ResourceRecordSet, RrType,
};
use log::{info, warn};
use serde_json::Value;
use std::env;
use std::error::Error;
use tokio_retry::Retry;
use tokio_retry::strategy::{ExponentialBackoff, jitter};

/// Where the DNS record points while no server is running. This address is
/// reserved for documentation (RFC 5737), so nobody can ever be given it.
/// Leaving the task's old IP there would send our traffic to whichever AWS
/// customer gets that IP next. Deleting the record would be worse for us:
/// resolvers can remember "no such name" for 15 minutes, which would hold up
/// the next game.
const PARKED_IP: &str = "192.0.2.1";

/// DNS TTL in seconds, short so a new server is picked up quickly.
const DNS_TTL: i64 = 60;

fn a_record(name: &str, ip: &str) -> Result<ResourceRecordSet> {
    Ok(ResourceRecordSet::builder()
        .name(name)
        .r#type(RrType::A)
        .ttl(DNS_TTL)
        .resource_records(ResourceRecord::builder().value(ip).build()?)
        .build()?)
}

/// Swaps `ip` for the parked address. Route 53 applies the pair together or not
/// at all, and the delete only matches if the record still holds `ip`, so a
/// server that's stopping can't undo the registration of a newer one.
fn park_changes(name: &str, ip: &str) -> Result<ChangeBatch> {
    let change = |action, ip| -> Result<Change> {
        Ok(Change::builder()
            .action(action)
            .resource_record_set(a_record(name, ip)?)
            .build()?)
    };
    Ok(ChangeBatch::builder()
        .changes(change(ChangeAction::Delete, ip)?)
        .changes(change(ChangeAction::Create, PARKED_IP)?)
        .build()?)
}

pub fn is_local() -> bool {
    if env::var("ECS_CONTAINER_METADATA_URI_V4").is_ok() {
        return false;
    }
    env::var("IS_LOCAL_MAC")
        .ok()
        .filter(|v| !v.is_empty())
        .expect("IS_LOCAL_MAC env var must be set and non-empty to run in local mode");
    true
}

pub fn is_test() -> bool {
    cfg!(feature = "test-support")
}

#[derive(Debug)]
pub struct ServiceDiscovery {
    ecs_client: EcsClient,
    route53_client: Route53Client,
    ec2_client: Ec2Client,
    cluster_name: String,
    hosted_zone_id: String,
    dns_name: String,
}

impl ServiceDiscovery {
    pub async fn new(
        cluster_name: String,
        hosted_zone_id: String,
        dns_name: String,
    ) -> Result<Self, Box<dyn Error>> {
        let region_provider = RegionProviderChain::default_provider();
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(region_provider)
            .load()
            .await;

        let ecs_client = EcsClient::new(&config);
        let route53_client = Route53Client::new(&config);
        let ec2_client = aws_sdk_ec2::Client::new(&config);

        Ok(ServiceDiscovery {
            ecs_client,
            route53_client,
            ec2_client,
            cluster_name,
            hosted_zone_id,
            dns_name,
        })
    }
    /// Get the public IP address of this ECS task
    pub async fn get_public_ip(&self) -> Result<String, Box<dyn Error>> {
        // First, get the task ARN from the ECS metadata endpoint
        let task_metadata_uri = env::var("ECS_CONTAINER_METADATA_URI_V4")
            .map_err(|_| "ECS_CONTAINER_METADATA_URI_V4 not found. Are you running in ECS?")?;

        let task_metadata_url = format!("{task_metadata_uri}/task");
        let response = reqwest::get(&task_metadata_url).await?;
        let task_metadata: Value = response.json().await?;

        let task_arn = task_metadata["TaskARN"]
            .as_str()
            .ok_or("TaskARN not found in metadata")?;

        // Now describe the task to get network details
        let describe_tasks_output = self
            .ecs_client
            .describe_tasks()
            .cluster(&self.cluster_name)
            .tasks(task_arn)
            .send()
            .await?;

        let task = describe_tasks_output
            .tasks()
            .first()
            .ok_or("No tasks found")?;

        // For Fargate tasks, get the public IP from the ENI attachment
        let attachments = task.attachments();
        for attachment in attachments {
            if attachment.r#type() == Some("ElasticNetworkInterface") {
                for detail in attachment.details() {
                    if detail.name() == Some("networkInterfaceId")
                        && let Some(eni_id) = detail.value()
                    {
                        return self.get_eni_public_ip(eni_id).await;
                    }
                }
            }
        }

        Err("Could not find public IP for task".into())
    }

    /// Get the public IP of an ENI using EC2 API
    async fn get_eni_public_ip(&self, eni_id: &str) -> Result<String, Box<dyn Error>> {
        let describe_response = self
            .ec2_client
            .describe_network_interfaces()
            .network_interface_ids(eni_id)
            .send()
            .await?;

        let network_interface = describe_response
            .network_interfaces()
            .first()
            .ok_or("Network interface not found")?;

        let public_ip = network_interface
            .association()
            .and_then(|assoc| assoc.public_ip())
            .ok_or("No public IP found on network interface")?;

        Ok(public_ip.to_string())
    }
    /// Update Route53 DNS record with the current public IP
    pub async fn update_dns_record(&self, ip_address: &str) -> Result<(), Box<dyn Error>> {
        let change = Change::builder()
            .action(ChangeAction::Upsert)
            .resource_record_set(a_record(&self.dns_name, ip_address)?)
            .build()?;

        let change_batch = ChangeBatch::builder().changes(change).build()?;

        let _change_response = self
            .route53_client
            .change_resource_record_sets()
            .hosted_zone_id(&self.hosted_zone_id)
            .change_batch(change_batch)
            .send()
            .await?;

        info!("DNS record updated successfully.",);

        Ok(())
    }

    /// Register this service on startup. Returns the IP it registered.
    pub async fn register(&self) -> Result<String, Box<dyn Error>> {
        info!("Discovering public IP address...");
        let public_ip = self.get_public_ip().await?;
        info!("Found public IP: {public_ip}");

        info!("Updating DNS record...");
        self.update_dns_record(&public_ip).await?;
        info!("Service registered at {}", self.dns_name);

        Ok(public_ip)
    }

    /// Stop pointing DNS at this task's IP, which AWS will give to someone else.
    pub async fn deregister(&self, public_ip: &str) -> Result<(), Box<dyn Error>> {
        self.route53_client
            .change_resource_record_sets()
            .hosted_zone_id(&self.hosted_zone_id)
            .change_batch(park_changes(&self.dns_name, public_ip)?)
            .send()
            .await?;
        info!("DNS record parked.");
        Ok(())
    }
}

pub async fn shutdown_server() -> Result<()> {
    if !is_local() {
        warn!("I am shutting down the server. I mean it!");
        let region_provider = RegionProviderChain::default_provider();
        let config = aws_config::defaults(BehaviorVersion::latest())
            .region(region_provider)
            .load()
            .await;

        let ecs_client = EcsClient::new(&config);
        let retry_strategy = ExponentialBackoff::from_millis(1000).map(jitter).take(5);

        Retry::start(retry_strategy, || async {
            ecs_client
                .update_service()
                .cluster("TriviaWizardServer")
                .service("trivia-wizard-fargate-service")
                .desired_count(0)
                .send()
                .await
        })
        .await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parking_replaces_only_this_servers_own_ip() {
        let batch = park_changes("ws-origin.example.com.", "198.51.100.7").unwrap();
        let changes: Vec<_> = batch
            .changes()
            .iter()
            .map(|c| {
                let set = c.resource_record_set().unwrap();
                // A delete has to match the live record exactly, TTL included.
                assert_eq!(set.ttl(), Some(DNS_TTL));
                (c.action().clone(), set.resource_records()[0].value())
            })
            .collect();
        assert_eq!(
            changes,
            [
                (ChangeAction::Delete, "198.51.100.7"),
                (ChangeAction::Create, PARKED_IP),
            ]
        );
    }
}
