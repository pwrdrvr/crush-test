//! Exclusive two-guest fleet. Every irreversible step is reconciled from the launch journal.
use crate::{
    cloud::{Client, Config},
    state::*,
};
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};
use uuid::Uuid;
pub const TYPE: &str = "c7a.4xlarge";
pub const ROLES: [&str; 2] = ["driver", "server"];
const PEERS: [(&str, &str, u16); 2] = [("server", "driver", 17831), ("driver", "server", 17832)];

#[derive(clap::Args)]
pub struct Fleet {
    #[arg(value_enum)]
    action: Action,
    state: PathBuf,
    #[arg(long)]
    zone: Option<String>,
    #[arg(long, default_value_t = 0.)]
    remaining: f64,
}
#[derive(Clone, clap::ValueEnum)]
enum Action {
    Preflight,
    Up,
    Verify,
    Down,
}

impl Config {
    pub(crate) fn alias(&self) -> Result<&str> {
        self.fleet
            .as_deref()
            .filter(|s| !s.is_empty() && !s.starts_with('-'))
            .context("configure fleet")
    }
    pub(crate) fn pool(&self) -> Result<&str> {
        self.slot_pool
            .as_deref()
            .filter(|s| !s.is_empty())
            .context("configure slot_pool")
    }
}
pub fn checked_id<'a>(id: &'a Value, prefix: &str) -> Result<&'a str> {
    let s = text(id)?;
    ensure!(
        s.starts_with(prefix)
            && s.len() > prefix.len()
            && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-'),
        "invalid resource identifier"
    );
    Ok(s)
}
fn grant(root: &Path, c: &Config) -> Result<Value> {
    let g = load(root.join("grant.json"))?;
    let state = json!({"allocation":g["allocationId"]});
    ensure!(
        deadline(&state, &g, Some(c.pool()?))? >= now() + 3600.,
        "need a live two-unit receipt with one hour remaining"
    );
    Ok(g)
}
fn verify_instance(i: &Value, h: &Value, c: &Config) -> Result<Value> {
    let disks = list(&i["BlockDeviceMappings"])?;
    ensure!(
        i["ClientToken"] == h["token"]
            && i["State"]["Name"] == "running"
            && i["InstanceType"] == TYPE
            && i["Placement"]["AvailabilityZone"] == h["az"]
            && h["az"] == c.zone
            && i["VpcId"] == c.vpc
            && i["SubnetId"] == c.subnet
            && i.get("InstanceLifecycle").is_none()
            && disks.len() == 1
            && disks[0]["Ebs"]["DeleteOnTermination"] == true
            && i["MetadataOptions"]["HttpTokens"] == "required",
        "unexpected guest configuration"
    );
    Ok(
        json!({"id":checked_id(&i["InstanceId"],"i-")?,"volume":checked_id(&disks[0]["Ebs"]["VolumeId"],"vol-")?,
 "ip":i["PrivateIpAddress"],"vpc":c.vpc,"subnet":c.subnet,"launch":text(&i["LaunchTime"])?}),
    )
}
fn owned(g: &Value, h: &Value, c: &Config) -> Result<()> {
    let name = text(&h["name"])?;
    ensure!(
        name.starts_with("crush-")
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            && g["GroupName"] == name
            && g["VpcId"] == c.vpc
            && h.get("sg").is_none_or(|s| s == &g["GroupId"])
            && list(&g["Tags"])?.contains(&json!({"Key":"CrushTest","Value":name})),
        "group owner mismatch"
    );
    Ok(())
}
pub async fn environment(client: &Client, data: &Value) -> Result<()> {
    let c = client.cfg()?;
    ensure!(
        data["account"] == c.account_id
            && data["region"] == c.region
            && data["fleet"] == c.alias()?
            && data["slot_pool"] == c.pool()?,
        "wrong deployment environment"
    );
    client.partition().await?;
    Ok(())
}
impl Client {
    async fn launch(&self, op: &str, items: &[&str]) -> Result<String> {
        let c = self.cfg()?;
        let path = c
            .launcher
            .as_deref()
            .filter(|p| p.is_absolute() && p.is_file())
            .context("configure absolute launcher")?;
        let out = timeout(
            Duration::from_secs(240),
            Command::new(path)
                .arg(op)
                .arg(if op == "zones" { &c.region } else { c.alias()? })
                .args(items)
                .env("AWS_PROFILE", self.profile()?)
                .env_remove("AWS_ACCESS_KEY_ID")
                .env_remove("AWS_SECRET_ACCESS_KEY")
                .env_remove("AWS_SESSION_TOKEN")
                .env_remove("AWS_SECURITY_TOKEN")
                .env("AWS_REGION", &c.region)
                .env("AWS_DEFAULT_REGION", &c.region)
                .env("AWS_PAGER", "")
                .env("CRUSH_REGION", &c.region)
                .env("CRUSH_FLEET", c.alias()?)
                .env("CRUSH_SLOT_POOL", c.pool()?)
                .env("CRUSH_ZONE", &c.zone)
                .env("CRUSH_VPC", &c.vpc)
                .env("CRUSH_SUBNET", &c.subnet)
                .env("CRUSH_ACCOUNT_ID", &c.account_id)
                .kill_on_drop(true)
                .output(),
        )
        .await??;
        ensure!(out.status.success(), "launcher {op} failed");
        Ok(String::from_utf8(out.stdout)?.trim().into())
    }
    async fn ec2(&self, op: &str, args: &[&str]) -> Result<Value> {
        self.aws("ec2", op, args).await
    }
    async fn instances(&self, filter: &str) -> Result<Vec<Value>> {
        let res = self
            .ec2("describe-instances", &["--filters", filter])
            .await?;
        let mut rows = Vec::new();
        for r in list(&res["Reservations"])? {
            rows.extend_from_slice(list(&r["Instances"])?);
        }
        Ok(rows)
    }
    async fn find(&self, h: &Value) -> Result<Option<Value>> {
        let token = text(&h["token"])?;
        Uuid::parse_str(token)?;
        let mut items = self
            .instances(&format!("Name=client-token,Values={token}"))
            .await?;
        ensure!(items.len() <= 1, "ambiguous launch token");
        if let Some(i) = items.first() {
            ensure!(
                i["ClientToken"] == token && h.get("id").is_none_or(|v| v == &i["InstanceId"]),
                "token ownership mismatch"
            );
        }
        Ok(items.pop())
    }
    async fn group(&self, id: &str) -> Result<Value> {
        let response = self
            .ec2("describe-security-groups", &["--group-ids", id])
            .await?;
        let groups = list(&response["SecurityGroups"])?;
        ensure!(
            groups.len() == 1
                && groups[0]["GroupId"] == id
                && groups[0]["VpcId"] == self.cfg()?.vpc,
            "unexpected security group"
        );
        Ok(groups[0].clone())
    }
    async fn base(&self) -> Result<String> {
        let sg = self.launch("sg", &[]).await?;
        checked_id(&json!(sg), "sg-")?;
        ensure!(
            self.group(&sg).await?["IpPermissions"] == json!([]),
            "shared ingress changed"
        );
        Ok(sg)
    }
    async fn preflight(&self) -> Result<String> {
        let c = self.cfg()?;
        self.partition().await?;
        ensure!(
            self.launch("zones", &[])
                .await?
                .lines()
                .any(|l| !l.contains("proposed") && l.split_whitespace().next() == Some(&c.zone)),
            "zone unavailable"
        );
        let offers = self
            .ec2(
                "describe-instance-type-offerings",
                &[
                    "--location-type",
                    "availability-zone",
                    "--filters",
                    &format!("Name=location,Values={}", c.zone),
                    &format!("Name=instance-type,Values={TYPE}"),
                ],
            )
            .await?;
        ensure!(
            !list(&offers["InstanceTypeOfferings"])?.is_empty(),
            "no offering"
        );
        let q = self
            .aws(
                "service-quotas",
                "get-service-quota",
                &["--service-code", "ec2", "--quota-code", "L-1216C47A"],
            )
            .await?;
        let mut used = 0.;
        for i in self
            .instances("Name=instance-state-name,Values=pending,running")
            .await?
        {
            if i.get("InstanceLifecycle").is_none() {
                used +=
                    num(&i["CpuOptions"]["CoreCount"])? * num(&i["CpuOptions"]["ThreadsPerCore"])?;
            }
        }
        ensure!(
            num(&q["Quota"]["Value"])? - used >= 32.,
            "insufficient quota"
        );
        self.base().await
    }
    async fn provision(&self, h: &Value) -> Result<Value> {
        let c = self.cfg()?;
        let token = text(&h["token"])?;
        self.launch(
            "up",
            &["--client-token", token, "--type", TYPE, "--az", &c.zone],
        )
        .await?;
        let i = self.find(h).await?.context("missing guest")?;
        let info = verify_instance(&i, h, c)?;
        ensure!(
            self.launch("id", &["--client-token", token]).await? == info["id"]
                && list(&i["SecurityGroups"])?.len() == 1
                && i["SecurityGroups"][0]["GroupId"] == h["base"],
            "launcher identity or base access"
        );
        Ok(info)
    }
    pub(crate) async fn up(&self, root: &Path, remaining: f64, owner: &str) -> Result<Value> {
        let c = self.cfg()?;
        let file = root.join("fleet.json");
        ensure!(
            !file.exists() && remaining.is_finite() && remaining >= self.reserve() + 1.,
            "fresh state and remaining budget required"
        );
        let g = grant(root, c)?;
        let base = self.preflight().await?;
        ensure!(grant(root, c)? == g, "receipt changed during preflight");
        let prefix = format!("crush-{:.16}", Uuid::new_v4().simple().to_string());
        let mut d = json!({"hosts":{},"owner":owner,"account":c.account_id,"region":c.region,"type":TYPE,"allocation":g["allocationId"],"fleet":c.alias()?,"slot_pool":c.pool()?,"reserve":self.reserve(),"started":now(),"grant_expires_ms":g["expiresAt"]});
        if let Some(v) = g.get("deadlineAt") {
            d["grant_expires_ms"] = json!(uint(v)?.min(uint(&g["expiresAt"])?));
        }
        for role in ROLES {
            d["hosts"][role] = json!({"az":c.zone,"base":base,"name":format!("{prefix}-{role}"),"token":Uuid::new_v4().to_string()});
        }
        atomic(&file, &serde_json::to_vec_pretty(&d)?, true)?;
        let (a, b) = tokio::join!(
            self.provision(&d["hosts"]["driver"]),
            self.provision(&d["hosts"]["server"])
        );
        for (role, info) in ROLES.into_iter().zip([a, b]) {
            d["hosts"][role]
                .as_object_mut()
                .unwrap()
                .extend(info?.as_object().unwrap().clone());
            save(&file, &d)?;
        }
        placement(&d["hosts"])?;
        for (role, peer, port) in PEERS {
            let name = text(&d["hosts"][role]["name"])?;
            let response = self
                .ec2(
                    "create-security-group",
                    &[
                        "--group-name",
                        name,
                        "--description",
                        "Crush Test temporary peer",
                        "--vpc-id",
                        &c.vpc,
                        "--tag-specifications",
                        &format!(
                            "ResourceType=security-group,Tags=[{{Key=CrushTest,Value={name}}}]"
                        ),
                    ],
                )
                .await?;
            let sg = checked_id(&response["GroupId"], "sg-")?;
            d["hosts"][role]["sg"] = json!(sg);
            d["hosts"][role]["ingress_only"] = json!(true);
            save(&file, &d)?;
            let group = self.group(sg).await?;
            owned(&group, &d["hosts"][role], c)?;
            let rules = &group["IpPermissionsEgress"];
            if !list(rules)?.is_empty() {
                self.ec2(
                    "revoke-security-group-egress",
                    &["--group-id", sg, "--ip-permissions", &rules.to_string()],
                )
                .await?;
            }
            self.ec2(
                "authorize-security-group-ingress",
                &[
                    "--group-id",
                    sg,
                    "--protocol",
                    "tcp",
                    "--port",
                    &port.to_string(),
                    "--cidr",
                    &format!("{}/32", text(&d["hosts"][peer]["ip"])?),
                ],
            )
            .await?;
            self.ec2(
                "modify-instance-attribute",
                &[
                    "--instance-id",
                    text(&d["hosts"][role]["id"])?,
                    "--groups",
                    &base,
                    sg,
                ],
            )
            .await?;
        }
        self.verify(root, 60.).await
    }
    pub(crate) async fn verify(&self, root: &Path, seconds: f64) -> Result<Value> {
        let d = load(root.join("fleet.json"))?;
        let c = self.cfg()?;
        environment(self, &d).await?;
        window(root, &d, c.pool()?, seconds)?;
        let hosts = &d["hosts"];
        placement(hosts)?;
        let base = self.base().await?;
        for (role, peer, port) in PEERS {
            let h = &hosts[role];
            let sg = checked_id(&h["sg"], "sg-")?;
            let group = self.group(sg).await?;
            owned(&group, h, c)?;
            let rules = list(&group["IpPermissions"])?;
            ensure!(rules.len() == 1, "peer ingress count");
            let r = &rules[0];
            ensure!(
                r["IpProtocol"] == "tcp"
                    && r["FromPort"] == port
                    && r["ToPort"] == port
                    && r["IpRanges"]
                        == json!([{"CidrIp":format!("{}/32",text(&hosts[peer]["ip"])?)}])
                    && ["Ipv6Ranges", "PrefixListIds", "UserIdGroupPairs"]
                        .iter()
                        .all(|k| r[*k] == json!([]))
                    && group["IpPermissionsEgress"] == json!([]),
                "wrong peer rules"
            );
            let i = self.find(h).await?.context("guest gone")?;
            let fields = verify_instance(&i, h, c)?;
            let ids = list(&i["SecurityGroups"])?
                .iter()
                .map(|g| &g["GroupId"])
                .collect::<Vec<_>>();
            ensure!(
                fields.as_object().unwrap().iter().all(|(k, v)| &h[k] == v)
                    && h["base"] == base
                    && ids.len() == 2
                    && ids.contains(&&h["sg"])
                    && ids.contains(&&h["base"]),
                "guest changed"
            );
        }
        window(root, &d, c.pool()?, seconds)?;
        Ok(d)
    }

    async fn terminate(&self, file: &Path, d: &mut Value, role: &str) -> Result<()> {
        let h = &d["hosts"][role];
        if h["terminated"].as_f64().is_none() {
            let item = self
                .find(h)
                .await?
                .context("no guest witness, reconcile launch token manually")?;
            let id = checked_id(&item["InstanceId"], "i-")?;
            ensure!(
                item["VpcId"] == self.cfg()?.vpc
                    || (item["State"]["Name"] == "terminated" && h["id"] == id),
                "wrong guest network"
            );
            let disks = list(&item["BlockDeviceMappings"])?;
            if let Some(m) = disks.first() {
                let volume = checked_id(&m["Ebs"]["VolumeId"], "vol-")?;
                ensure!(
                    disks.len() == 1 && h.get("volume").is_none_or(|v| v == volume),
                    "disk mismatch"
                );
                d["hosts"][role]["volume"] = json!(volume);
            }
            d["hosts"][role]["id"] = json!(id);
            save(file, d)?;
            let h = &d["hosts"][role];
            if !matches!(
                item["State"]["Name"].as_str(),
                Some("terminated" | "shutting-down")
            ) {
                self.launch("down", &["--client-token", text(&h["token"])?])
                    .await?;
            }
            if item["State"]["Name"] != "terminated" {
                let mut found = false;
                for _ in 0..40 {
                    if self
                        .find(h)
                        .await?
                        .is_some_and(|i| i["State"]["Name"] == "terminated")
                    {
                        found = true;
                        break;
                    }
                    sleep(Duration::from_secs(3)).await;
                }
                ensure!(found, "termination unknown");
            }
            d["hosts"][role]["terminated"] = json!(now());
            save(file, d)?;
        }
        let h = &d["hosts"][role];
        if h["disk_deleted"] != true {
            let v = checked_id(&h["volume"], "vol-").context("missing disk witness")?;
            for _ in 0..24 {
                let disks = self
                    .ec2(
                        "describe-volumes",
                        &["--filters", &format!("Name=volume-id,Values={v}")],
                    )
                    .await?;
                if list(&disks["Volumes"])?.is_empty() {
                    d["hosts"][role]["disk_deleted"] = json!(true);
                    save(file, d)?;
                    return Ok(());
                }
                sleep(Duration::from_secs(3)).await;
            }
            anyhow::bail!("disk still present");
        }
        Ok(())
    }
    pub(crate) async fn down(&self, root: &Path, owner: Option<&str>) -> Result<()> {
        let file = root.join("fleet.json");
        let mut d = load(&file)?;
        ensure!(owner.is_none_or(|id| d["owner"] == id), "different owner");
        environment(self, &d).await?;
        let c = self.cfg()?;
        if d["clean"] == true
            && d["closed"].is_number()
            && ROLES.iter().all(|r| {
                d["hosts"][r]["terminated"].is_number() && d["hosts"][r]["disk_deleted"] == true
            })
        {
            return Ok(());
        }
        d["clean"] = json!(false);
        save(&file, &d)?;
        // Always attempt both, even when one launch never returned a guest.
        let first = self.terminate(&file, &mut d, "driver").await;
        let second = self.terminate(&file, &mut d, "server").await;
        first?;
        second?;
        for role in ROLES {
            let h = &d["hosts"][role];
            let name = checked_id(&h["name"], "crush-")?;
            let tag = format!("Name=tag:CrushTest,Values={name}");
            let by_name = format!("Name=group-name,Values={name}");
            let args = ["--filters", &tag, &by_name];
            let result = self.ec2("describe-security-groups", &args).await?;
            for group in list(&result["SecurityGroups"])? {
                owned(group, h, c)?;
                self.ec2(
                    "delete-security-group",
                    &["--group-id", checked_id(&group["GroupId"], "sg-")?],
                )
                .await?;
            }
            ensure!(
                list(&self.ec2("describe-security-groups", &args).await?["SecurityGroups"])?
                    .is_empty(),
                "leftover peer group"
            );
        }
        ensure!(
            self.base().await? == d["hosts"]["driver"]["base"],
            "shared group changed"
        );
        d["clean"] = json!(true);
        d["closed"] = json!(now());
        save(file, &d)
    }
}
impl Fleet {
    pub async fn run(self, client: &Client) -> Result<Value> {
        let c = client.cfg()?;
        ensure!(self.zone.is_none_or(|z| z == c.zone), "wrong zone");
        let root = &self.state;
        match self.action {
            Action::Preflight => {
                client.preflight().await?;
            }
            Action::Up => {
                let _guard = claim(root)?;
                let owner = Uuid::new_v4().to_string();
                if let Err(err) = client.up(root, self.remaining, &owner).await {
                    if load(root.join("fleet.json")).is_ok_and(|d| d["owner"] == owner) {
                        client
                            .down(root, Some(&owner))
                            .await
                            .context("launch failed and cleanup incomplete")?;
                    }
                    return Err(err);
                }
            }
            Action::Down => {
                let _guard = claim(root)?;
                client.down(root, None).await?;
            }
            Action::Verify => {
                client.verify(root, 60.).await?;
            }
        }
        Ok(json!({"verified":true}))
    }
}
