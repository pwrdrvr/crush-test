//! Temporary security group rules and revision-guarded Lambda configuration.
use crate::{
    cloud::{Client, Config},
    fleet::{checked_id, environment},
    state::{list, load, text, uint},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::{BTreeSet, HashSet},
    net::Ipv4Addr,
    path::Path,
    time::Duration,
};
use tokio::time::{sleep, timeout};

const RUNTIME: &str = "provided.al2023";
const PORT: u16 = 17831;

#[derive(Serialize, Deserialize)]
pub(super) struct Access {
    trial: String,
    owner: String,
    server: String,
    target: String,
    pub(super) sources: Vec<Value>,
    layer: String,
    memory_mb: u64,
}

struct Rule {
    group: String,
    direction: &'static str,
    id: String,
}

fn retain_grants(rules: &mut Vec<Rule>, receipts: Vec<Result<Rule>>) -> Result<()> {
    let mut result = Ok(());
    for receipt in receipts {
        match receipt {
            Ok(rule) => rules.push(rule),
            Err(e) => result = Err(e),
        }
    }
    result
}

// A pool has at most four sources. Join every setup/teardown, including after
// the first failure. Dropping unfinished futures could strand an active worker.
async fn together<T>(items: &[Value], op: impl AsyncFn(&Value) -> Result<T>) -> Result<Vec<T>> {
    ensure!((1..=4).contains(&items.len()), "invalid source count");
    let run = async |i: usize| match items.get(i) {
        Some(item) => Some(op(item).await),
        None => None,
    };
    let (a, b, c, d) = tokio::join!(run(0), run(1), run(2), run(3));
    [a, b, c, d].into_iter().flatten().collect()
}

fn only(rows: &Value) -> Result<&Value> {
    let [row] = list(rows)? else {
        bail!("expected one AWS resource")
    };
    Ok(row)
}

fn stack(c: &Config, i: usize) -> String {
    if i == 0 {
        c.stack().to_owned()
    } else {
        format!("{}-{}", c.stack(), i + 1)
    }
}

async fn outputs(client: &Client, name: &str) -> Result<Value> {
    let reply = client
        .aws("cloudformation", "describe-stacks", &["--stack-name", name])
        .await?;
    let stack = only(&reply["Stacks"])?;
    ensure!(
        matches!(
            stack["StackStatus"].as_str(),
            Some("CREATE_COMPLETE" | "UPDATE_COMPLETE" | "UPDATE_ROLLBACK_COMPLETE")
        ) && list(&stack["Tags"])?.contains(&json!({"Key":"Project","Value":"crush-test"})),
        "worker stack ownership or status"
    );
    let mut fields = serde_json::Map::new();
    for row in list(&stack["Outputs"])? {
        ensure!(
            fields
                .insert(text(&row["OutputKey"])?.into(), row["OutputValue"].clone())
                .is_none(),
            "duplicate worker output"
        );
    }
    let info = Value::Object(fields);
    ensure!(info["Function"] == name, "wrong worker function");
    checked_id(&info["WorkerGroup"], "sg-")?;
    Ok(info)
}

fn layer_prefix(c: &Config, partition: &str) -> String {
    format!(
        "arn:{partition}:lambda:{}:{}:layer:{}:",
        c.region,
        c.account_id,
        c.layer()
    )
}

fn ready(status: &Value, c: &Config) -> Result<()> {
    ensure!(
        status["runtime"] == RUNTIME
            && status["ready"] == true
            && status["idle"] == true
            && status["sources"] == c.count()
            && status["memory_matches_config"] == true
            && status["memory_mb"] == c.memory_mb.unwrap_or(4096),
        "require an idle, active Rust pool with configured memory"
    );
    Ok(())
}

fn idle() -> Value {
    json!({"Variables":{"CRUSH_TRIAL":"","CRUSH_TARGET":""}})
}

impl Access {
    pub(super) async fn prepare(
        client: &Client,
        data: &Value,
        trial: &str,
        n: usize,
    ) -> Result<Self> {
        let c = client.cfg()?;
        ensure!((1..=c.count()).contains(&n), "source count exceeds pool");
        let names = (0..n).map(|i| json!(stack(c, i))).collect::<Vec<_>>();
        let sources = together(&names, async |name| outputs(client, text(name)?).await).await?;
        let status = client.status().await?;
        ready(&status, c)?;
        let partition = client.partition().await?;
        let server = &data["hosts"]["server"];
        let access = Self {
            trial: trial.into(),
            owner: text(&data["owner"])?.into(),
            server: checked_id(&server["sg"], "sg-")?.into(),
            target: text(&server["ip"])?.into(),
            sources,
            layer: format!(
                "{}{}",
                layer_prefix(c, &partition),
                uint(&status["layer_version"])?
            ),
            memory_mb: uint(&status["memory_mb"])?,
        };
        access.validate(c, data, trial, &partition)?;
        Ok(access)
    }

    fn validate(&self, c: &Config, data: &Value, trial: &str, partition: &str) -> Result<()> {
        let host = &data["hosts"]["server"];
        ensure!(
            self.trial == trial
                && self.owner == text(&data["owner"])?
                && self.server == checked_id(&host["sg"], "sg-")?
                && self.target == text(&host["ip"])?
                && self.target.parse::<Ipv4Addr>()?.is_private()
                && host["vpc"] == c.vpc
                && host["subnet"] == c.subnet
                && host["az"] == c.zone,
            "trial or server ownership mismatch"
        );
        let version = self
            .layer
            .strip_prefix(&layer_prefix(c, partition))
            .context("wrong layer owner")?;
        ensure!(
            version.parse::<u64>()? > 0
                && version.bytes().all(|b| b.is_ascii_digit())
                && !version.starts_with('0')
                && matches!(self.memory_mb, 2048 | 4096),
            "invalid worker signature"
        );
        ensure!(
            (1..=c.count()).contains(&self.sources.len()),
            "invalid sources"
        );
        let mut groups = HashSet::new();
        for (i, info) in self.sources.iter().enumerate() {
            let group = checked_id(&info["WorkerGroup"], "sg-")?;
            ensure!(
                info["Function"] == stack(c, i)
                    && group != self.server
                    && data["hosts"]["driver"]["sg"] != group
                    && host["base"] != group
                    && groups.insert(group),
                "unexpected or duplicate source"
            );
        }
        Ok(())
    }

    fn armed(&self) -> Value {
        json!({"Variables":{"CRUSH_TRIAL":self.trial,"CRUSH_TARGET":self.target}})
    }

    fn check_worker(&self, c: &Config, info: &Value, f: &Value, arm: bool) -> Result<()> {
        ensure!(
            f["FunctionName"] == info["Function"]
                && f["Runtime"] == RUNTIME
                && f["Handler"] == "bootstrap"
                && f["Timeout"] == 100
                && f["Architectures"] == json!(["x86_64"])
                && f["VpcConfig"]["VpcId"] == c.vpc
                && f["VpcConfig"]["SubnetIds"] == json!([c.subnet])
                && f["VpcConfig"]["SecurityGroupIds"] == json!([info["WorkerGroup"]])
                && only(&f["Layers"])?["Arn"] == self.layer
                && f["MemorySize"] == self.memory_mb,
            "worker runtime, placement or signature changed"
        );
        if arm {
            ensure!(
                f["State"] == "Active"
                    && f["LastUpdateStatus"] == "Successful"
                    && f["Environment"] == idle(),
                "worker not active and idle"
            );
        } else {
            ensure!(
                f["Environment"] == idle() || f["Environment"] == self.armed(),
                "different active trial or target"
            );
        }
        Ok(())
    }

    async fn config(&self, client: &Client, info: &Value) -> Result<Value> {
        client
            .aws(
                "lambda",
                "get-function-configuration",
                &["--function-name", text(&info["Function"])?],
            )
            .await
    }

    async fn inspect(&self, client: &Client, info: &Value, arm: bool) -> Result<()> {
        ensure!(
            outputs(client, text(&info["Function"])?).await? == *info,
            "worker stack changed"
        );
        let f = self.config(client, info).await?;
        self.check_worker(client.cfg()?, info, &f, arm)?;
        if arm {
            let group = text(&info["WorkerGroup"])?;
            let response = client
                .aws("ec2", "describe-security-groups", &["--group-ids", group])
                .await?;
            let sg = only(&response["SecurityGroups"])?;
            let rule = only(&sg["IpPermissionsEgress"])?;
            ensure!(
                sg["GroupId"] == group
                    && sg["VpcId"] == client.cfg()?.vpc
                    && sg["IpPermissions"] == json!([])
                    && rule["IpProtocol"] == "tcp"
                    && rule["FromPort"] == 1
                    && rule["ToPort"] == 1
                    && rule["IpRanges"] == json!([{"CidrIp":"127.0.0.1/32"}])
                    && ["Ipv6Ranges", "PrefixListIds", "UserIdGroupPairs"]
                        .iter()
                        .all(|k| rule[*k] == json!([])),
                "unexpected worker access"
            );
        }
        Ok(())
    }

    async fn update(&self, client: &Client, info: &Value, arm: bool) -> Result<()> {
        let desired = if arm { self.armed() } else { idle() };
        // Bind each write to a fresh revision, including recovery. A timed-out
        // setup may still be updating, so wait for it before disarming.
        let mut f = self.config(client, info).await?;
        if !arm {
            while f["LastUpdateStatus"] == "InProgress" {
                sleep(Duration::from_secs(2)).await;
                f = self.config(client, info).await?;
            }
        }
        self.check_worker(client.cfg()?, info, &f, arm)?;
        if f["Environment"] == desired {
            return Ok(());
        }
        client
            .aws(
                "lambda",
                "update-function-configuration",
                &[
                    "--function-name",
                    text(&info["Function"])?,
                    "--revision-id",
                    text(&f["RevisionId"])?,
                    "--environment",
                    &desired.to_string(),
                ],
            )
            .await?;
        loop {
            let f = self.config(client, info).await?;
            self.check_worker(client.cfg()?, info, &f, false)?;
            if f["LastUpdateStatus"] == "Successful" && f["Environment"] == desired {
                ensure!(!arm || f["State"] == "Active", "worker no longer active");
                return Ok(());
            }
            ensure!(f["LastUpdateStatus"] != "Failed", "Lambda update failed");
            sleep(Duration::from_secs(2)).await;
        }
    }

    async fn update_pool(&self, client: &Client, arm: bool) -> Result<()> {
        together(&self.sources, async |source| {
            timeout(Duration::from_secs(90), self.update(client, source, arm))
                .await
                .context("Lambda update timed out")?
        })
        .await?;
        Ok(())
    }

    pub(super) async fn witnesses(&self, client: &Client) -> Result<Value> {
        let groups = self
            .sources
            .iter()
            .map(|s| &s["WorkerGroup"])
            .collect::<Vec<_>>();
        let filters = json!([
            {"Name":"group-id","Values":groups},
            {"Name":"subnet-id","Values":[client.cfg()?.subnet]}
        ]);
        let rows = client
            .aws(
                "ec2",
                "describe-network-interfaces",
                &["--filters", &filters.to_string()],
            )
            .await?;
        self.addresses(&rows)
    }

    fn addresses(&self, rows: &Value) -> Result<Value> {
        ensure!(
            rows["NextToken"].is_null(),
            "incomplete network interface list"
        );
        let mut addresses = Vec::new();
        for info in &self.sources {
            let mut ips = BTreeSet::new();
            for nic in list(&rows["NetworkInterfaces"])? {
                if nic["InterfaceType"] != "lambda" {
                    continue;
                }
                let [group] = list(&nic["Groups"])? else {
                    continue;
                };
                if group["GroupId"] != info["WorkerGroup"] {
                    continue;
                }
                for address in list(&nic["PrivateIpAddresses"])? {
                    let ip = text(&address["PrivateIpAddress"])?;
                    ensure!(
                        ip.parse::<Ipv4Addr>()?.is_private() && ip != self.target,
                        "invalid Lambda ENI"
                    );
                    ips.insert(ip);
                }
            }
            ensure!(!ips.is_empty(), "missing Lambda ENI");
            addresses.push(ips);
        }
        Ok(json!(addresses))
    }

    async fn authorize(&self, client: &Client, source: &Value, egress: bool) -> Result<Rule> {
        let worker = text(&source["WorkerGroup"])?;
        let (group, peer, direction) = if egress {
            (worker, self.server.as_str(), "egress")
        } else {
            (self.server.as_str(), worker, "ingress")
        };
        let permissions = json!([{
            "IpProtocol":"tcp","FromPort":PORT,"ToPort":PORT,
            "UserIdGroupPairs":[{"GroupId":peer,"Description":self.trial}]
        }]);
        let response = client
            .aws(
                "ec2",
                &format!("authorize-security-group-{direction}"),
                &[
                    "--group-id",
                    group,
                    "--ip-permissions",
                    &permissions.to_string(),
                ],
            )
            .await?;
        let row = only(&response["SecurityGroupRules"])?;
        Ok(Rule {
            group: group.into(),
            direction,
            id: checked_id(&row["SecurityGroupRuleId"], "sgr-")?.into(),
        })
    }

    async fn grant(&self, client: &Client, rules: &mut Vec<Rule>) -> Result<()> {
        for egress in [false, true] {
            // Keep all successful receipts even if a sibling failed in this batch.
            let receipts = together(&self.sources, async |info| {
                Ok(self.authorize(client, info, egress).await)
            })
            .await?;
            retain_grants(rules, receipts)?;
        }
        Ok(())
    }

    pub(super) async fn run(
        &self,
        client: &Client,
        work: impl Future<Output = Result<()>>,
    ) -> Result<()> {
        together(&self.sources, async |info| {
            self.inspect(client, info, true).await
        })
        .await?;
        let mut rules = Vec::new();
        let grant = self.grant(client, &mut rules).await;
        let granted = grant.is_ok();
        let result = async {
            grant?;
            self.update_pool(client, true).await?;
            work.await
        }
        .await;
        let cleanup = async {
            let disarm = if granted {
                self.update_pool(client, false).await
            } else {
                Ok(())
            };
            let revoke = revoke_all(client, rules).await;
            // On a lost response a rule may exist without a receipt.
            if !granted {
                let remaining = self.pending(client).await?;
                revoke_all(client, remaining).await?;
            }
            disarm?;
            revoke?;
            client.status().await?;
            Ok::<_, anyhow::Error>(())
        }
        .await;
        cleanup.with_context(|| {
            format!(
                "cleanup incomplete, run elastic recover with --trial {}",
                self.trial
            )
        })?;
        result
    }

    fn collect_rules(&self, group: &str, reply: &Value, rules: &mut Vec<Rule>) -> Result<()> {
        ensure!(reply["NextToken"].is_null(), "incomplete rule list");
        let egress = group != self.server;
        for row in list(&reply["SecurityGroupRules"])? {
            if row["Description"] != self.trial {
                continue;
            }
            let peer = checked_id(&row["ReferencedGroupInfo"]["GroupId"], "sg-")?;
            let allowed = if egress {
                peer == self.server
            } else {
                self.sources.iter().any(|s| s["WorkerGroup"] == peer)
            };
            let id = checked_id(&row["SecurityGroupRuleId"], "sgr-")?;
            ensure!(
                row["GroupId"] == group
                    && row["IsEgress"] == egress
                    && row["IpProtocol"] == "tcp"
                    && row["FromPort"] == PORT
                    && row["ToPort"] == PORT
                    && allowed
                    && !rules.iter().any(|rule| rule.id == id),
                "unrecognized trial access"
            );
            rules.push(Rule {
                group: group.into(),
                direction: if egress { "egress" } else { "ingress" },
                id: id.into(),
            });
        }
        Ok(())
    }

    async fn pending(&self, client: &Client) -> Result<Vec<Rule>> {
        let mut rules = Vec::new();
        let mut groups = vec![self.server.as_str()];
        for info in &self.sources {
            groups.push(text(&info["WorkerGroup"])?);
        }
        for group in groups {
            let reply = client
                .aws(
                    "ec2",
                    "describe-security-group-rules",
                    &["--filters", &format!("Name=group-id,Values={group}")],
                )
                .await?;
            self.collect_rules(group, &reply, &mut rules)?;
        }
        Ok(rules)
    }
}

async fn revoke_all(client: &Client, rules: Vec<Rule>) -> Result<()> {
    let mut result = Ok(());
    for rule in rules.into_iter().rev() {
        let response = client
            .aws(
                "ec2",
                &format!("revoke-security-group-{}", rule.direction),
                &[
                    "--group-id",
                    &rule.group,
                    "--security-group-rule-ids",
                    &rule.id,
                ],
            )
            .await;
        result = result.and(response.and_then(|v| {
            ensure!(
                v["Return"] != false,
                "security group rule revocation failed"
            );
            Ok(())
        }));
    }
    result
}

pub(super) async fn recover(client: &Client, root: &Path, trial: &str) -> Result<()> {
    // Recovery is allowed after lease expiry. Never require a pristine fleet
    // here: the server can have several trial-specific ingress rules.
    let data = load(root.join("fleet.json"))?;
    let access: Access = serde_json::from_value(load(root.join(trial).join("access.json"))?)?;
    environment(client, &data).await?;
    let c = client.cfg()?;
    access.validate(c, &data, trial, &client.partition().await?)?;
    let name = text(&data["hosts"]["server"]["name"])?;
    let response = client
        .aws(
            "ec2",
            "describe-security-groups",
            &["--group-ids", &access.server],
        )
        .await?;
    let sg = only(&response["SecurityGroups"])?;
    ensure!(
        name.starts_with("crush-")
            && sg["GroupName"] == name
            && sg["GroupId"] == access.server
            && sg["VpcId"] == c.vpc
            && list(&sg["Tags"])?.contains(&json!({"Key":"CrushTest","Value":name})),
        "server security group owner mismatch"
    );
    together(&access.sources, async |info| {
        access.inspect(client, info, false).await
    })
    .await?;
    // Inspect *all* peer rules before the first mutation, including the shared server group.
    let rules = access.pending(client).await?;
    let disarm = access.update_pool(client, false).await;
    let revoke = revoke_all(client, rules).await;
    disarm?;
    revoke?;
    ensure!(
        access.pending(client).await?.is_empty(),
        "remaining trial rules"
    );
    client.status().await?;
    Ok(())
}

#[cfg(test)]
#[path = "access_tests.rs"]
mod tests;
