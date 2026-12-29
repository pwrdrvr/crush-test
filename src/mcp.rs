//! One immutable profile per stdio connection. No path or shell tools.
use crate::{DOCS, PROFILES, SKILL, Study, attach::Preset, catalog, check, cloud::Client, profile};
use anyhow::{Result, ensure};
use rmcp::{ErrorData, RoleServer, ServerHandler, ServiceExt, model::*, service::RequestContext};
use serde_json::{Value, json};

const NAME: &str = "crush-test";
const URI: &str = "skill://crush-test/SKILL.md";

const DESCRIPTION: &str =
    "Plan off-host HTTP comparisons, check load profiles and interpret arrival traces.";
const FILES: [(&str, &str, &str); 4] = [
    (URI, "SKILL.md", SKILL),
    (
        "skill://crush-test/references/client.md",
        "references/client.md",
        DOCS,
    ),
    (
        "skill://crush-test/references/operator.md",
        "references/operator.md",
        crate::OPERATOR,
    ),
    (
        "skill://crush-test/references/measurement.md",
        "references/measurement.md",
        crate::REFERENCE,
    ),
];
type Context = RequestContext<RoleServer>;

fn skill() -> Skill {
    Skill::new(
        URI,
        SkillFrontmatter::new(NAME, DESCRIPTION),
        SkillResources::Files(
            FILES
                .iter()
                .map(|(uri, _, text)| SkillResource::from_bytes(*uri, text.as_bytes()))
                .collect(),
        ),
    )
}

struct Server {
    client: Client,
    tools: Vec<Tool>,
    preset: Option<Preset>,
}

fn tool(
    name: &'static str,
    description: &'static str,
    properties: Value,
    required: &[&str],
    cloud: bool,
) -> Tool {
    let schema = json!({"type":"object","properties":properties,"required":required,"additionalProperties":false});
    Tool::new(name, description, schema.as_object().unwrap().clone()).with_annotations(
        ToolAnnotations::new()
            .read_only(true)
            .destructive(false)
            .idempotent(true)
            .open_world(cloud),
    )
}

impl Server {
    fn new(client: Client, allow_aws: bool, preset: Option<Preset>) -> Self {
        let panels = catalog();
        let mut tools = vec![
            tool(
                "crush_test_series_plan",
                "Validate a comparison design and return balanced paired windows. Offline, no file access or traffic.",
                json!({"spec":{"type":"object"}}),
                &["spec"],
                false,
            ),
            tool(
                "crush_test_preflight",
                "Validate supplied generator, target and plan values for an attached run. Does not access files, SSH or AWS.",
                json!({"generator":{"type":"object"},"target":{"type":"object"},"plan":{"type":"object"},"link":{"type":"object"}}),
                &["generator", "target", "plan"],
                false,
            ),
            tool(
                "crush_test_skill",
                "Read the bundled off-host benchmark skill or its client, operator and measurement guides.",
                json!({"path":{"type":"string","enum":FILES.map(|(_,path,_)| path)}}),
                &[],
                false,
            ),
            tool(
                "crush_test_doctor",
                "Show offline capabilities and how a profile was selected. No AWS calls.",
                json!({}),
                &[],
                false,
            ),
            tool(
                "crush_test_profile",
                "Get an example plan for crush_test_check. No traffic.",
                json!({"name":{"type":"string","enum":PROFILES}}),
                &["name"],
                false,
            ),
            tool(
                "crush_test_check",
                "Validate a supplied HTTP plan and compute its digest. No file access.",
                json!({"plan":{"type":"object"}}),
                &["plan"],
                false,
            ),
            tool(
                "crush_test_plan",
                "Estimate time, disk and budget for the pinned reference fixture. Never launches guests or traffic.",
                json!({
                    "panels":{"type":"array","items":{"type":"string","enum":panels.keys().collect::<Vec<_>>()},"minItems":1,"uniqueItems":true},
                    "cached":{"type":"boolean"},"s3":{"type":"boolean"},"compare_lambda":{"type":"boolean"}
                }),
                &["panels"],
                false,
            ),
        ];
        if allow_aws {
            tools.push(tool(
                "crush_test_identity",
                "Read STS identity and check the configured account. Returns no identifiers.",
                json!({}),
                &[],
                true,
            ));
            if client.configured() {
                tools.push(tool("crush_test_pool_status","Read worker placement, access, readiness and deployed layer metadata without invoking workers.",json!({}),&[],true));
            }
        }
        if preset.is_some() {
            tools.push(tool(
                "crush_test_ready",
                "Inspect the operator-bound attachment and plan digest without connecting.",
                json!({}),
                &[],
                false,
            ));
            tools.push(tool("crush_test_run","Send HTTP traffic once to the operator-bound target. Requires explicit authorization. Use the digest from crush_test_ready.",
                json!({"plan_hash":{"type":"string","pattern":"^[a-f0-9]{64}$"}}),&["plan_hash"],true)
                .with_annotations(ToolAnnotations::new().read_only(false).destructive(true).idempotent(false).open_world(true)));
            tools.push(tool(
                "crush_test_audit_run",
                "Replay the bound trial offline and return aggregate counts and latencies.",
                json!({}),
                &[],
                false,
            ));
        }
        Self {
            client,
            tools,
            preset,
        }
    }
    async fn run(&self, name: &str, args: Value) -> Result<Value> {
        let preset = || {
            self.preset
                .as_ref()
                .ok_or_else(|| anyhow::anyhow!("no bound run"))
        };
        match name {
            "crush_test_ready" => preset()?.preview(),
            "crush_test_run" => {
                preset()?
                    .run(args["plan_hash"].as_str().unwrap_or_default())
                    .await
            }
            "crush_test_audit_run" => preset()?
                .audit()
                .map_err(|_| anyhow::anyhow!("no matching complete run")),
            "crush_test_preflight" => crate::attach::preflight(args),
            "crush_test_series_plan" => crate::attach::series::preview(args["spec"].clone()),
            "crush_test_skill" => {
                let path = match args.get("path") {
                    None => "SKILL.md",
                    Some(value) => value.as_str().unwrap_or_default(),
                };
                let Some((uri, _, markdown)) = FILES.iter().find(|(_, name, _)| *name == path)
                else {
                    anyhow::bail!("unknown skill file");
                };
                Ok(json!({"uri":uri,"markdown":markdown}))
            }
            "crush_test_doctor" => Ok(self.client.doctor()),
            "crush_test_profile" => Ok(serde_json::from_str(profile(
                args["name"].as_str().unwrap_or_default(),
            )?)?),
            "crush_test_check" => check(
                &serde_json::from_value(args["plan"].clone())
                    .map_err(|_| anyhow::anyhow!("invalid plan fields"))?,
            ),
            "crush_test_plan" => {
                serde_json::from_value::<Study>(args)?.estimate(self.client.reserve())
            }
            "crush_test_identity" => self.client.identity().await,
            "crush_test_pool_status" => self.client.status().await,
            _ => anyhow::bail!("unknown tool"),
        }
    }
}

impl ServerHandler for Server {
    fn get_info(&self) -> ServerConfig {
        ServerConfig::new(ServerCapabilities::builder().enable_tools().enable_resources().enable_prompts().enable_skills().build())
          .with_server_info(Implementation::new(NAME,env!("CARGO_PKG_VERSION")))
          .with_instructions("Read skill://crush-test/SKILL.md or call crush_test_skill. Planning and checks are read-only. Only crush_test_run sends traffic and requires an operator-bound trial and authorization.")
    }
    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(self.tools.clone()))
    }
    fn get_tool(&self, name: &str) -> Option<Tool> {
        self.tools.iter().find(|t| t.name == name).cloned()
    }
    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        _: Context,
    ) -> Result<CallToolResponse, ErrorData> {
        let tool = self
            .get_tool(&request.name)
            .ok_or_else(|| ErrorData::invalid_params("tool unavailable", None))?;
        let args = request.arguments.unwrap_or_default();
        let schema = &tool.input_schema;
        if args
            .keys()
            .any(|key| schema["properties"].get(key).is_none())
            || schema["required"]
                .as_array()
                .unwrap()
                .iter()
                .any(|k| !args.contains_key(k.as_str().unwrap()))
        {
            return Err(ErrorData::invalid_params(
                "unexpected or missing arguments",
                None,
            ));
        }
        let result = match self.run(&request.name, Value::Object(args)).await {
            Ok(value) => CallToolResult::structured(value),
            Err(err) => CallToolResult::structured_error(json!({"error":err.to_string()})),
        };
        Ok(result.into())
    }
    async fn list_skills(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> Result<ListSkillsResult, ErrorData> {
        Ok(ListSkillsResult::with_all_items(vec![skill()]))
    }
    async fn get_skill(
        &self,
        req: GetSkillRequestParams,
        _: Context,
    ) -> Result<GetSkillResult, ErrorData> {
        if req.uri != URI {
            return Err(ErrorData::invalid_params("unknown skill", None));
        }
        Ok(GetSkillResult::new(skill()))
    }
    async fn list_resources(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(
            FILES
                .iter()
                .map(|(uri, name, _)| Resource::new(*uri, *name).with_mime_type("text/markdown"))
                .collect(),
        ))
    }
    async fn read_resource(
        &self,
        req: ReadResourceRequestParams,
        _: Context,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let (_, _, text) = FILES
            .iter()
            .find(|(uri, _, _)| *uri == req.uri)
            .ok_or_else(|| ErrorData::resource_not_found("unknown resource", None))?;
        Ok(ReadResourceResult::new(vec![ResourceContents::text(*text, req.uri)]).into())
    }
    async fn list_prompts(
        &self,
        _: Option<PaginatedRequestParams>,
        _: Context,
    ) -> Result<ListPromptsResult, ErrorData> {
        Ok(ListPromptsResult::with_all_items(vec![Prompt::new(
            NAME,
            Some(DESCRIPTION),
            None,
        )]))
    }
    async fn get_prompt(
        &self,
        req: GetPromptRequestParams,
        _: Context,
    ) -> Result<GetPromptResponse, ErrorData> {
        if req.name != NAME || req.arguments.is_some_and(|a| !a.is_empty()) {
            return Err(ErrorData::invalid_params(
                "unknown prompt or arguments",
                None,
            ));
        }
        Ok(GetPromptResult::new(vec![PromptMessage::new_text(Role::User, SKILL)]).into())
    }
}

pub async fn serve(
    client: Client,
    allow_aws: bool,
    allow_run: Option<std::path::PathBuf>,
) -> Result<()> {
    ensure!(
        !allow_aws || client.selected(),
        "--allow-aws requires a profile at startup"
    );
    let service = Server::new(client, allow_aws, allow_run.map(Preset::load).transpose()?)
        .serve(rmcp::transport::stdio())
        .await?;
    service.waiting().await?;
    Ok(())
}
