mod common;

use common::*;
use rholet_protocol::{Event, PluginState, ToolStatus, TurnOutcome};
use serde_json::{Value, json};
use std::fs;

const AUTO: &str = r#"{"plugins":{"permissions":{"config":{"mode":"auto"}}}}"#;

fn active(client: &Client) -> Vec<&str> {
    let plugins = client.state().plugins.iter();
    plugins
        .filter(|p| p.state == PluginState::Active)
        .map(|p| p.name.as_str())
        .collect()
}

#[tokio::test]
async fn plugins_load_when_they_are_first_needed() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    assert!(!active(&client).contains(&"agent-loop"));
    client.ask("hi").await;
    assert_eq!(
        active(&client),
        [
            "agent-loop",
            "anthropic",
            "codemode",
            "context",
            "permissions",
            "skills",
            "subagent",
            "tools"
        ]
    );
}

#[tokio::test]
async fn codemode_runs_javascript_and_composes_tools() {
    let home = Home::new(AUTO).await;
    home.write("input.txt", "hello");
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"const text = await tools.read({path: 'input.txt'}); return text.trim() + ' world'"}"#)
        .await;
    assert!(answer.contains("Script completed"), "{answer}");
    assert!(answer.contains("hello world"), "{answer}");
}

#[tokio::test]
async fn codemode_limits_tool_call_memory_before_it_reaches_the_host() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"const big = 'x'.repeat(1024 * 1024 + 1); await tools.write({path: 'big.txt', content: big}); return 'bad'"}"#)
        .await;
    assert!(answer.contains("Script failed"), "{answer}");
    assert!(answer.contains("arguments exceed"), "{answer}");
    assert!(!home.path("cwd/big.txt").exists());
}

#[tokio::test]
async fn codemode_reports_script_errors_and_keeps_state() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"store('answer', 41); return load('answer') + 1"}"#)
        .await;
    assert!(answer.contains("Script completed"), "{answer}");
    assert!(answer.contains("42"), "{answer}");
    let answer = client
        .ask(r#"call codemode {"script":"return typeof process + ':' + load('answer')"}"#)
        .await;
    assert!(answer.contains("undefined:41"), "{answer}");
    let answer = client
        .ask(r#"call codemode {"script":"throw new Error('broken')"}"#)
        .await;
    assert!(answer.contains("Script failed"), "{answer}");
    assert!(answer.contains("broken"), "{answer}");
    let answer = client
        .ask(r#"call codemode {"script":"try { store('', 1) } catch (error) {}; store('valid', 2); return load('valid')"}"#)
        .await;
    assert!(answer.contains("Script completed"), "{answer}");
    let answer = client
        .ask(r#"call codemode {"script":"return load('valid')"}"#)
        .await;
    assert!(answer.contains("2"), "{answer}");
}

#[tokio::test]
async fn codemode_rejects_malformed_unicode_store_keys() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;

    let input = json!({"script":"store('�', 2); try { store('😀'.slice(0, 1), 1) } catch (error) { return error.message }; return 'bad'"});
    let answer = client.ask(&format!("call codemode {input}")).await;
    assert!(answer.contains("well-formed Unicode"), "{answer}");
    assert!(!answer.contains("bad"), "{answer}");
    let answer = client.ask(r#"call codemode {"script":"return load('�')"}"#).await;
    assert!(answer.contains("2"), "{answer}");
}

#[tokio::test]
async fn codemode_discovers_tools_and_runs_calls_in_parallel() {
    let home = Home::new(AUTO).await;
    home.write("one.txt", "one");
    home.write("two.txt", "two");
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"const docs = await api({query: 'read'}); const values = await Promise.all([tools.read({path: 'one.txt'}), tools.read({path: 'two.txt'})]); return docs.includes('declare function read') + ':' + values.join('/')"}"#)
        .await;
    assert!(answer.contains("true:1\tone/1\ttwo"), "{answer}");
}

#[tokio::test]
async fn codemode_times_out_computing_scripts() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;

    let input = json!({"script": "// @options: {\"timeout_ms\": 50}\nwhile (true) {}"});
    let answer = client.ask(&format!("call codemode {input}")).await;
    assert!(answer.contains("Script failed"), "{answer}");
    assert!(answer.contains("timed out"), "{answer}");

    let input = json!({"script": "// @options: {\"timeout_ms\": 50}\nwhile (true) await null"});
    let answer = client.ask(&format!("call codemode {input}")).await;
    assert!(answer.contains("Script failed"), "{answer}");
    assert!(answer.contains("timed out"), "{answer}");
}

#[tokio::test]
async fn codemode_reports_a_timeout_during_its_own_setup_as_a_timeout() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;

    let input = json!({"script": "// @options: {\"timeout_ms\": 1}\nreturn 1"});
    let answer = client.ask(&format!("call codemode {input}")).await;
    assert!(answer.contains("the script timed out after 1 ms"), "{answer}");
}

#[tokio::test]
async fn codemode_keeps_errors_that_only_mention_an_interruption() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;

    let input = json!({"script": "throw new Error('the transfer was interrupted')"});
    let answer = client.ask(&format!("call codemode {input}")).await;
    assert!(answer.contains("the transfer was interrupted"), "{answer}");
    assert!(!answer.contains("timed out"), "{answer}");
}

#[tokio::test]
async fn codemode_only_hides_direct_tools_but_keeps_them_scriptable() {
    let home = Home::new(
        r#"{"plugins":{"permissions":{"config":{"mode":"auto"}},"codemode":{"config":{"mode":"only"}}}}"#,
    )
    .await;
    home.write("input.txt", "hidden");
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"return await tools.read({path: 'input.txt'})"}"#)
        .await;
    assert!(answer.contains("hidden"), "{answer}");
    let request = home.model.request(0);
    let tools: Vec<_> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["codemode"]);
    let description = request["tools"][0]["description"].as_str().unwrap();
    assert!(description.contains("Script-callable tools"), "{description}");
    assert!(
        description.chars().count() <= 1000,
        "{}",
        description.chars().count()
    );
}

#[tokio::test]
async fn codemode_description_stays_within_provider_limits_when_the_tool_list_is_long() {
    let home = Home::new(r#"{"plugins":{"many":{"path":"many.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/many.ts"),
        r#"export default (rholet) => {
          for (let index = 0; index < 30; index++) {
            rholet.tools.register({
              name: "very_long_scriptable_tool_name_number_" + index,
              description: "", parameters: { type: "object" },
              permission: () => ({ kind: "none" }), run: () => "ok",
            });
          }
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;

    assert_eq!(client.ask("hi").await, "echo: hi");
    let request = home.model.request(0);
    let description = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "codemode")
        .unwrap()["description"]
        .as_str()
        .unwrap();
    assert!(
        description.chars().count() <= 1000,
        "{}",
        description.chars().count()
    );
    assert!(
        description.contains("Discover script-callable tools"),
        "{description}"
    );
}

#[tokio::test]
async fn codemode_exact_tool_names_win_over_normalized_aliases() {
    let home = Home::new(r#"{"plugins":{"aliases":{"path":"aliases.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/aliases.ts"),
        r#"export default (rholet) => {
          for (const [name, result] of [["collision-probe", "hyphen"], ["collision_probe", "exact"]]) {
            rholet.tools.register({
              name, description: "", parameters: { type: "object" },
              permission: () => ({ kind: "none" }), run: () => result,
            });
          }
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"return await tools.collision_probe({})"}"#)
        .await;
    assert!(answer.contains("exact"), "{answer}");
}

#[tokio::test]
async fn codemode_case_insensitive_names_ignore_a_tools_own_alias() {
    let home = Home::new(r#"{"plugins":{"hyphen":{"path":"hyphen.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/hyphen.ts"),
        r#"export default (rholet) => {
          rholet.tools.register({
            name: "hyphen-probe", description: "", parameters: { type: "object" },
            permission: () => ({ kind: "none" }), run: () => "hyphen",
          });
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"return await tools.HyphenProbe({})"}"#)
        .await;
    assert!(answer.contains("hyphen"), "{answer}");
}

#[tokio::test]
async fn codemode_serializes_tools_that_do_not_allow_parallel_calls() {
    let home = Home::new(r#"{"plugins":{"probe":{"path":"probe.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/probe.ts"),
        r#"export default (rholet) => {
          let active = 0;
          let overlapped = false;
          rholet.tools.register({
            name: "overlap_probe", description: "", parameters: { type: "object" },
            permission: () => ({ kind: "none" }),
            run: async () => {
              if (active > 0) overlapped = true;
              active++;
              await rholet.sleep(50);
              active--;
              return overlapped ? "overlap" : "clean";
            },
          });
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"const results = await Promise.all([tools.overlap_probe({}), tools.overlap_probe({})]); return results.join(',')"}"#)
        .await;
    assert!(answer.contains("clean,clean"), "{answer}");
    assert!(!answer.contains("overlap"), "{answer}");
}

#[tokio::test]
async fn codemode_only_mode_is_not_charged_for_hidden_tools_in_the_context_budget() {
    let home = Home::new(
        r#"{"plugins":{"codemode":{"config":{"mode":"only"}},"context":{"config":{"system_prompt":"","context_tokens":{"*":1000},"output_reserve_tokens":0}}}}"#,
    )
    .await;
    let mut client = home.session().await;

    assert_eq!(client.ask("hi").await, "echo: hi");
    let request = home.model.request(0);
    let tools: Vec<_> = request["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(tools, ["codemode"]);
}

#[tokio::test]
async fn codemode_guidance_reaches_models_with_a_custom_context_plugin() {
    let home = Home::new(
        r#"{"slots":{"context":"plain"},"plugins":{"plain":{"path":"plain.ts"},"codemode":{"config":{"mode":"only"}}}}"#,
    )
    .await;
    fs::write(
        home.path("config/rholet/plain.ts"),
        r#"export default (rholet) => {
          rholet.context.register({
            build: ({ messages }) => ({ system: "custom system", messages }),
          });
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;

    assert_eq!(client.ask("hi").await, "echo: hi");
    let request = home.model.request(0);
    let system = request["system"][0]["text"].as_str().unwrap();
    assert!(system.starts_with("custom system"), "{system}");
    let description = request["tools"][0]["description"].as_str().unwrap();
    assert!(description.contains("Script-callable tools"), "{description}");
}

#[tokio::test]
async fn codemode_only_still_hides_tools_when_another_hook_removes_codemode() {
    let home = Home::new(
        r#"{"plugins":{"codemode":{"config":{"mode":"only"}},"remove-codemode":{"path":"remove.ts"}}}"#,
    )
    .await;
    fs::write(
        home.path("config/rholet/remove.ts"),
        r#"export default (rholet) => {
          rholet.hooks.on("model.prepare", (payload) => ({
            tools: payload.tools.filter((tool) => tool.name !== "codemode"),
          }));
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;

    assert_eq!(client.ask("hi").await, "echo: hi");
    let request = home.model.request(0);
    assert_eq!(request["tools"].as_array().map_or(0, Vec::len), 0);
}

#[tokio::test]
async fn codemode_nested_tools_keep_session_permissions() {
    let home = Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"readonly"}}}}"#).await;
    let mut client = home.session().await;

    let answer = client
        .ask(r#"call codemode {"script":"await tools.write({path: 'blocked.txt', content: 'no'}); return 'bad'"}"#)
        .await;
    assert!(answer.contains("Script failed"), "{answer}");
    assert!(
        answer.contains("read-only") || answer.contains("denied"),
        "{answer}"
    );
    assert!(!home.path("cwd/blocked.txt").exists());
}

#[tokio::test]
async fn a_command_can_expand_into_a_prompt() {
    let home = Home::new(r#"{"plugins":{"expand":{"path":"expand.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/expand.ts"),
        "export default (r) => { r.commands.register({ name: 'expand', run: (args) => ({ prompt: `expanded ${args}` }) }) }",
    )
    .unwrap();
    let mut client = home.session().await;

    let direct = client
        .call("command.run", json!({"name": "expand", "args": "hello"}))
        .await;
    assert_eq!(direct["prompt"], json!("expanded hello"));
    let result = client.prompt("/expand hello").await;
    assert_eq!(result["type"], json!("queued"));
    client.until_idle().await;
    assert_eq!(
        client.state().final_text().as_deref(),
        Some("echo: expanded hello")
    );
}

#[tokio::test]
async fn agent_skills_can_be_invoked_as_slash_commands() {
    let home = Home::new(AUTO).await;
    home.write(
        ".agents/skills/project-skill/SKILL.md",
        "---\nname: project-skill\ndescription: Handles slash work. Use when the task is slash invoked.\n---\n\nFollow the slash skill.\n",
    );
    let mut client = home.session().await;

    let commands = client.call("command.list", json!({})).await;
    let command = commands
        .as_array()
        .unwrap()
        .iter()
        .find(|command| command["name"] == "project-skill")
        .expect("the skill is a slash command");
    assert_eq!(
        command["description"],
        json!("Handles slash work. Use when the task is slash invoked.")
    );
    assert_eq!(command["plugin"], json!("skills"));

    let result = client.prompt("/project-skill tidy this").await;
    assert_eq!(result["type"], json!("queued"));
    client.until_idle().await;
    let request = home.model.request(0).to_string();
    assert!(request.contains("Follow the slash skill"), "{request}");
    assert!(request.contains("tidy this"), "{request}");
}

#[tokio::test]
async fn a_skill_written_during_a_session_can_be_invoked_immediately() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    client.call("command.list", json!({})).await;
    home.write(
        ".agents/skills/fresh-skill/SKILL.md",
        "---\nname: fresh-skill\ndescription: Handles fresh work. Use when the task is fresh.\n---\n\nFresh instructions.\n",
    );

    let result = client.prompt("/fresh-skill use it now").await;
    assert_eq!(result["type"], json!("queued"));
    client.until_idle().await;
    let request = home.model.request(0).to_string();
    assert!(request.contains("Fresh instructions"), "{request}");
    assert!(request.contains("use it now"), "{request}");
}

#[tokio::test]
async fn agent_skills_are_listed_and_activated_on_demand() {
    let home = Home::new(AUTO).await;
    home.write(
        ".agents/skills/project-skill/SKILL.md",
        "---\nname: project-skill\ndescription: Handles project work. Use when the task concerns the project.\n---\n\nFollow the project skill.\n",
    );
    home.write(".agents/skills/project-skill/references/details.md", "details\n");
    let user = home.path("home/.agents/skills/user-skill");
    fs::create_dir_all(&user).unwrap();
    fs::write(
        user.join("SKILL.md"),
        "---\nname: user-skill\ndescription: Helps everywhere. Use when no project skill fits.\n---\n\nFollow the user skill.\n",
    )
    .unwrap();
    let shadowed = home.path("home/.agents/skills/project-skill");
    fs::create_dir_all(&shadowed).unwrap();
    fs::write(
        shadowed.join("SKILL.md"),
        "---\nname: project-skill\ndescription: The shadowed user version.\n---\n\nShadowed.\n",
    )
    .unwrap();

    let mut client = home.session().await;
    assert_eq!(client.ask("hi").await, "echo: hi");
    let first = home.model.request(0);
    let system = first["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("<name>project-skill</name>"), "{system}");
    assert!(system.contains("<name>user-skill</name>"), "{system}");
    assert!(
        system.contains("Use when the task concerns the project"),
        "{system}"
    );
    assert!(!system.contains("Follow the project skill"), "{system}");
    assert!(!system.contains("The shadowed user version"), "{system}");
    let tool = home.model.request(0)["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "activate_skill")
        .cloned()
        .expect("the activation tool is offered");
    assert_eq!(
        tool["input_schema"]["properties"]["name"]["enum"],
        json!(["project-skill", "user-skill"])
    );

    let answer = client
        .ask(r#"call activate_skill {"name": "project-skill"}"#)
        .await;
    assert!(answer.contains("Follow the project skill"), "{answer}");
    assert!(answer.contains("Skill directory: "), "{answer}");
    assert!(answer.contains("<file>references/details.md</file>"), "{answer}");
    assert!(!answer.contains("name: project-skill"), "{answer}");
}

#[tokio::test]
async fn skills_added_during_a_session_join_the_next_turn() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    assert_eq!(client.ask("hi").await, "echo: hi");
    assert!(
        !home.model.request(0)["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "activate_skill")
    );

    home.write(
        ".agents/skills/late-skill/SKILL.md",
        "---\nname: late-skill\ndescription: Handles late work. Use when the task is late.\n---\n\nLate instructions.\n",
    );
    assert_eq!(client.ask("again").await, "echo: again");
    let second = home.model.request(1);
    let system = second["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("<name>late-skill</name>"), "{system}");
    let tool = second["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|tool| tool["name"] == "activate_skill")
        .expect("the activation tool appears");
    assert_eq!(
        tool["input_schema"]["properties"]["name"]["enum"],
        json!(["late-skill"])
    );
    assert!(
        client
            .events
            .iter()
            .any(|event| matches!(event.event, Event::CommandsChanged))
    );
    let commands = client.call("command.list", json!({})).await;
    assert!(
        commands
            .as_array()
            .unwrap()
            .iter()
            .any(|command| command["name"] == "late-skill"),
        "{commands}"
    );
}

#[tokio::test]
async fn a_broken_or_invalid_skill_does_not_hide_valid_ones() {
    let home = Home::new(AUTO).await;
    let valid = home.path("home/.agents/skills/valid-skill");
    fs::create_dir_all(&valid).unwrap();
    fs::write(
        valid.join("SKILL.md"),
        "---\nname: valid-skill\ndescription: Handles valid work. Use when the task is valid.\n---\n\nValid instructions.\n",
    )
    .unwrap();
    let broken = home.project().join(".agents/skills/broken-skill");
    fs::create_dir_all(&broken).unwrap();
    std::os::unix::fs::symlink("SKILL.md", broken.join("SKILL.md")).unwrap();
    home.write(
        ".agents/skills/empty-skill/SKILL.md",
        "---\nname: valid-skill\ndescription: # only a comment\n---\n\nInvalid instructions.\n",
    );

    let mut client = home.session().await;
    assert_eq!(client.ask("hi").await, "echo: hi");
    let first = home.model.request(0);
    let system = first["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("<name>valid-skill</name>"), "{system}");
    assert!(system.contains("Handles valid work"), "{system}");
    assert!(!system.contains("Invalid instructions"), "{system}");
}

#[tokio::test]
async fn a_denied_skill_file_cannot_be_activated_through_its_directory() {
    let rules = r#"{"plugins":{"permissions":{"config":{"mode":"auto","deny":["activate_skill(.agents/skills/project-skill/SKILL.md)"]}}}}"#;
    let home = Home::new(rules).await;
    home.write(
        ".agents/skills/project-skill/SKILL.md",
        "---\nname: project-skill\ndescription: Handles project work. Use when the task concerns the project.\n---\n\nProject instructions.\n",
    );

    let mut client = home.session().await;
    client
        .prompt(r#"call activate_skill {"name": "project-skill"}"#)
        .await;
    let event = client.until(|e| matches!(e, Event::ToolFinished { .. })).await;
    assert!(matches!(
        event,
        Event::ToolFinished {
            status: ToolStatus::Denied,
            ..
        }
    ));
}

#[tokio::test]
async fn a_linked_skill_file_uses_the_package_directory_for_resources() {
    let home = Home::new(AUTO).await;
    home.write(
        "shared/instructions.md",
        "---\nname: linked-skill\ndescription: Handles linked work. Use when the task is linked.\n---\n\nLinked instructions.\n",
    );
    home.write(".agents/skills/linked-skill/references/details.md", "details\n");
    std::os::unix::fs::symlink(
        "../../../shared/instructions.md",
        home.project().join(".agents/skills/linked-skill/SKILL.md"),
    )
    .unwrap();

    let mut client = home.session().await;
    let answer = client
        .ask(r#"call activate_skill {"name": "linked-skill"}"#)
        .await;
    assert!(answer.contains("Linked instructions"), "{answer}");
    assert!(answer.contains(".agents/skills/linked-skill"), "{answer}");
    assert!(answer.contains("<file>references/details.md</file>"), "{answer}");
}

#[tokio::test]
async fn project_skill_links_cannot_escape_but_user_links_can() {
    let home = Home::new(AUTO).await;
    let outside_skill = home.path("outside/escape-skill");
    fs::create_dir_all(&outside_skill).unwrap();
    fs::write(
        outside_skill.join("SKILL.md"),
        "---\nname: escape-skill\ndescription: Handles escape work. Use when the task is an escape.\n---\n\nEscape instructions.\n",
    )
    .unwrap();
    let project_skills = home.project().join(".agents/skills");
    fs::create_dir_all(&project_skills).unwrap();
    std::os::unix::fs::symlink(&outside_skill, project_skills.join("escape-skill")).unwrap();

    let user_skill = home.path("central/user-skill");
    fs::create_dir_all(&user_skill).unwrap();
    fs::write(
        user_skill.join("SKILL.md"),
        "---\nname: user-skill\ndescription: Handles user work. Use when the task is for the user.\n---\n\nUser instructions.\n",
    )
    .unwrap();
    let user_skills = home.path("home/.agents/skills");
    fs::create_dir_all(&user_skills).unwrap();
    std::os::unix::fs::symlink(&user_skill, user_skills.join("user-skill")).unwrap();

    home.write(
        ".agents/skills/project-skill/SKILL.md",
        "---\nname: project-skill\ndescription: Handles project work. Use when the task concerns the project.\n---\n\nProject instructions.\n",
    );
    home.write(".agents/skills/project-skill/references/details.md", "details\n");
    let outside_resources = home.path("outside-resources");
    fs::create_dir_all(&outside_resources).unwrap();
    fs::write(outside_resources.join("secret.txt"), "secret\n").unwrap();
    std::os::unix::fs::symlink(
        &outside_resources,
        home.project().join(".agents/skills/project-skill/linked"),
    )
    .unwrap();

    let mut client = home.session().await;
    assert_eq!(client.ask("hi").await, "echo: hi");
    let first = home.model.request(0);
    let system = first["system"][0]["text"].as_str().unwrap();
    assert!(!system.contains("escape-skill"), "{system}");
    assert!(system.contains("<name>user-skill</name>"), "{system}");

    let answer = client
        .ask(r#"call activate_skill {"name": "project-skill"}"#)
        .await;
    assert!(answer.contains("<file>references/details.md</file>"), "{answer}");
    assert!(!answer.contains("linked/"), "{answer}");
    assert!(!answer.contains("secret.txt"), "{answer}");
}

#[tokio::test]
async fn an_explicitly_configured_shared_skill_root_is_still_scanned() {
    let home = Home::new("").await;
    let shared = home.path("shared-skills");
    fs::create_dir_all(shared.join("shared-skill")).unwrap();
    fs::write(
        shared.join("shared-skill/SKILL.md"),
        "---\nname: shared-skill\ndescription: Handles shared work. Use when the task is shared.\n---\n\nShared instructions.\n",
    )
    .unwrap();
    fs::create_dir_all(home.project().join(".agents")).unwrap();
    std::os::unix::fs::symlink(&shared, home.project().join(".agents/skills")).unwrap();
    let config = json!({
        "plugins": {
            "permissions": {"config": {"mode": "auto"}},
            "skills": {"config": {"directories": [shared.to_string_lossy()]}}
        }
    })
    .to_string();
    home.configure(&config);

    let mut client = home.session().await;
    assert_eq!(client.ask("hi").await, "echo: hi");
    let first = home.model.request(0);
    let system = first["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("<name>shared-skill</name>"), "{system}");
}

#[tokio::test]
async fn the_anthropic_plugin_sends_a_well_formed_conversation() {
    let home = Home::new(AUTO).await;
    home.write("AGENTS.md", "always use tabs");
    home.write("a.txt", "alpha\n");
    let mut client = home.session().await;
    client.ask("hi").await;
    let answer = client.ask(r#"calls read {"path": "a.txt"} | ls {}"#).await;
    assert_eq!(answer, "done: 1\talpha & AGENTS.md\na.txt");

    let request = home.model.request(2);
    assert_eq!(request["model"], "test");
    let system = request["system"][0]["text"].as_str().unwrap();
    assert!(system.contains("always use tabs") && system.contains(home.project().to_str().unwrap()));
    let roles: Vec<_> = request["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m["role"].as_str().unwrap())
        .collect();
    assert_eq!(roles, ["user", "assistant", "user", "assistant", "user"]);
    assert_eq!(
        request["messages"][1]["content"],
        json!([{"type": "thinking", "thinking": "hmm", "signature": "sig"}, {"type": "text", "text": "echo: hi"}])
    );
    assert_eq!(
        request["messages"][4]["content"][1]["cache_control"],
        json!({"type": "ephemeral"})
    );
    let usage = client.state().usage;
    assert_eq!(
        (usage.input_tokens, usage.output_tokens, usage.cache_read_tokens),
        (30, 21, 9)
    );
}

#[tokio::test]
async fn the_openai_plugin_also_serves_other_endpoints() {
    let home = Home::new(AUTO).await;
    let url = &home.model.url;
    let extra = json!({
        "plugins": {
            "permissions": {"config": {"mode": "auto"}},
            "openai": {"config": {"endpoints": {"local": {"base_url": format!("{url}/v1")}}}},
        }
    });
    home.configure(&extra.to_string());
    home.write("a.txt", "alpha\n");
    let mut client = home.session().await;
    for model in ["openai/gpt", "local/llama"] {
        client.call("session.update", json!({"model": model})).await;
        assert_eq!(client.ask("hi").await, "echo: hi");
        assert_eq!(
            client.ask(r#"call read {"path": "a.txt"}"#).await,
            "done: 1\talpha"
        );
    }
    let ids: std::collections::HashSet<_> = client.state().tools.iter().map(|t| &t.call_id).collect();
    assert_eq!(ids.len(), 2);
    let messages = home.model.request(2)["messages"].clone();
    assert_eq!(messages[0]["role"], "system");
    let call = &messages[4]["tool_calls"][0];
    assert_eq!(
        call["function"],
        json!({"name": "read", "arguments": "{\"path\":\"a.txt\"}"})
    );
    assert_eq!(messages[5]["tool_call_id"], call["id"]);
    let models = client.call("model.list", json!({})).await;
    assert_eq!(models.as_array().unwrap().len(), 6);
    assert!(models.as_array().unwrap().contains(&json!("local/small")));
}

#[tokio::test]
async fn an_overloaded_model_is_retried_and_a_missing_one_explained() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    assert_eq!(client.ask("flaky").await, "echo: flaky");
    assert_eq!(client.state().messages.len(), 2);
    assert!(client.state().notices[0].text.contains("Overloaded; retrying"));
    client.call("session.update", json!({"model": "nobody/x"})).await;
    client.ask("hi").await;
    let error = "no plugin provides the models of nobody".to_owned();
    assert_eq!(client.state().last_outcome, Some(TurnOutcome::Failed { error }));
}

#[tokio::test]
async fn the_file_tools_edit_search_and_explain_mistakes() {
    let home = Home::new(AUTO).await;
    home.write("src/a.rs", "fn one() {}\nfn two() {}\n");
    let mut client = home.session().await;
    let mut call = async |call: &str| client.ask(call).await.trim_start_matches("done: ").to_owned();
    assert_eq!(
        call(r#"call edit {"path": "src/a.rs", "old_text": "two", "new_text": "$& three"}"#).await,
        "replaced 1 occurrence in src/a.rs"
    );
    assert_eq!(home.read("src/a.rs").unwrap(), "fn one() {}\nfn $& three() {}\n");
    assert!(
        call(r#"call edit {"path": "src/a.rs", "old_text": "fn", "new_text": "x"}"#)
            .await
            .contains("2 times")
    );
    assert_eq!(
        call(r#"call grep {"pattern": "three", "glob": "*.rs"}"#).await,
        "src/a.rs:2: fn $& three() {}"
    );
    assert_eq!(call(r#"call glob {"pattern": "*.rs"}"#).await, "src/a.rs");
    assert_eq!(
        call(r#"call read {"path": "src/a.rs", "limit": 1}"#).await,
        "1\tfn one() {}\n(1 more lines; continue with offset 2)"
    );
    assert_eq!(
        call(r#"call read {"file": "x"}"#).await,
        "invalid input: input.path is required"
    );
    assert_eq!(call(r#"call nope {}"#).await, "there is no tool named nope");
    assert_eq!(
        call(r#"call bash {"command": "echo out; exit 3"}"#).await,
        "out\n(exit code 3)"
    );
    assert!(
        call(r#"call bash {"command": "sleep 9", "timeout_seconds": 1}"#)
            .await
            .contains("still running as exec")
    );
}

#[tokio::test]
async fn permissions_allow_ask_and_refuse_by_rule() {
    let rules = r#"{"plugins":{"permissions":{"config":{"allow":["bash(echo *)"],"deny":["bash(rm *)","read(secret*)"]}}}}"#;
    let home = Home::new(rules).await;
    home.write("secret.txt", "s");
    std::os::unix::fs::symlink("/etc", home.project().join("etc")).unwrap();
    let mut client = home.session().await;
    let mut verdict = async |call: &str| {
        client.prompt(call).await;
        let event = client
            .until(|e| matches!(e, Event::ApprovalRequested { .. } | Event::ToolFinished { .. }))
            .await;
        let verdict = match event {
            Event::ToolFinished { status, .. } => status,
            _ => {
                let id = client.state().approvals[0].id.clone();
                client
                    .call("approval.respond", json!({"approval_id": id, "decision": "deny"}))
                    .await;
                ToolStatus::AwaitingApproval
            }
        };
        client.until_idle().await;
        verdict
    };
    assert_eq!(
        verdict(r#"call bash {"command": "echo a && echo b"}"#).await,
        ToolStatus::Completed
    );
    assert_eq!(
        verdict(r#"call bash {"command": "echo a; touch b"}"#).await,
        ToolStatus::AwaitingApproval
    );
    assert_eq!(
        verdict(r#"call bash {"command": "echo $(touch b)"}"#).await,
        ToolStatus::AwaitingApproval
    );
    assert_eq!(
        verdict(r#"call bash {"command": "echo a > b"}"#).await,
        ToolStatus::AwaitingApproval
    );
    assert_eq!(
        verdict(r#"call bash {"command": "true; rm -rf x"}"#).await,
        ToolStatus::Denied
    );
    assert_eq!(
        verdict(r#"call read {"path": "secret.txt"}"#).await,
        ToolStatus::Denied
    );
    assert_eq!(
        verdict(r#"call read {"path": "etc/hostname"}"#).await,
        ToolStatus::AwaitingApproval
    );
    assert_eq!(verdict(r#"call ls {}"#).await, ToolStatus::Completed);
}

#[tokio::test]
async fn an_always_answer_covers_later_calls_and_outlives_the_process() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    client
        .prompt(r#"call write {"path": "a.txt", "content": "a"}"#)
        .await;
    client
        .until(|e| matches!(e, Event::ApprovalRequested { .. }))
        .await;
    assert_eq!(client.state().approvals[0].detail, "+a");
    let id = client.state().approvals[0].id.clone();
    client
        .call(
            "approval.respond",
            json!({"approval_id": id, "decision": "allow_always"}),
        )
        .await;
    client.until_idle().await;
    let id = client.session.id.clone();
    home.ok(&["stop", id.as_str()]).await;
    let mut client = home.attach(&id).await;
    assert_eq!(
        client
            .ask(r#"call edit {"path": "a.txt", "old_text": "a", "new_text": "b"}"#)
            .await,
        "done: replaced 1 occurrence in a.txt"
    );
}

#[tokio::test]
async fn external_plugins_replace_tools_providers_and_the_loop() {
    let home = Home::new("").await;
    fs::write(
        home.path("swap.ts"),
        r#"import { definePlugin } from "@rholet/sdk";
        export default definePlugin((rholet) => {
          rholet.tools.register({
            name: "read", description: "", parameters: { type: "object" },
            permission: () => ({ kind: "none" }), run: ({ path }, { output }) => { output("live"); return `mine ${path}`; },
          });
          rholet.providers.register({
            id: "fake",
            async *stream({ messages, tools }) {
              yield { type: "text", text: `${messages.length} messages, ` };
              yield { type: "text", text: `${tools.length} tools` };
            },
          });
          rholet.loop.register({
            async run(turn) {
              await turn.runTool({ type: "tool_call", id: "own", name: "read", input: { path: "x" } });
              await turn.generate({ model: "fake/x", messages: turn.messages(), tools: [] });
            },
          });
          rholet.rpc.expose("count", async ({ by }: { by: number }) => {
            const next = (rholet.state.get<number>("n") ?? 0) + by;
            rholet.state.set("n", next);
            rholet.events.emit("counted", { next });
            return next;
          });
        });"#,
    )
    .unwrap();
    home.configure(r#"{"slots":{"loop":"swap"},"plugins":{"swap":{"path":"../../swap.ts"}}}"#);
    let mut client = home.session().await;
    assert_eq!(client.ask("hi").await, "1 messages, 0 tools");
    assert_eq!(
        client.state().tools[0].content,
        [rholet_protocol::Block::Text {
            text: "mine x".into()
        }]
    );
    assert_eq!(home.model.count(), 0);

    let count = json!({"plugin": "swap", "method": "count", "params": {"by": 2}});
    assert_eq!(client.call("plugin.call", count.clone()).await, 2);
    let event = client.until(|e| matches!(e, Event::Custom { .. })).await;
    assert_eq!(
        event,
        Event::Custom {
            plugin: "swap".into(),
            name: "counted".into(),
            payload: json!({"next": 2})
        }
    );
    client.call("plugin.reload", json!({"name": "swap"})).await;
    assert_eq!(client.call("plugin.call", count).await, 4);
}

#[tokio::test]
async fn config_reload_restarts_plugins_with_the_new_configuration() {
    let home = Home::new(r#"{"plugins":{"probe":{"path":"probe.ts","config":{"value":"before"}}}}"#).await;
    fs::write(
        home.path("config/rholet/probe.ts"),
        r#"export default (rholet) => {
          rholet.state.set("value", rholet.config.value);
        }"#,
    )
    .unwrap();
    let client = home.session().await;
    let value = async || {
        client.call("session.get", json!({})).await["state"]["plugin_state"]["probe"]["value"].clone()
    };
    eventually("the probe loads with the initial configuration", async || {
        value().await == json!("before")
    })
    .await;

    home.configure(r#"{"plugins":{"probe":{"path":"probe.ts","config":{"value":"after"}}}}"#);
    client.call("config.reload", json!({})).await;

    assert_eq!(value().await, json!("after"));
    let probe = client
        .call("plugin.list", json!({}))
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["name"] == "probe")
        .cloned()
        .unwrap();
    assert_eq!(probe["state"], json!("active"));

    home.configure(
        r#"{"plugins":{"probe":{"enabled":false,"path":"probe.ts","config":{"value":"disabled"}}}}"#,
    );
    client.call("config.reload", json!({})).await;
    let probe = client
        .call("plugin.list", json!({}))
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["name"] == "probe")
        .cloned()
        .unwrap();
    assert_eq!(probe["state"], json!("disabled"));
    assert_eq!(value().await, json!("after"));
}

#[tokio::test]
async fn config_reload_unloads_plugins_activated_while_it_waits() {
    let home = Home::new(r#"{"plugins":{"slow":{"path":"slow.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/slow.ts"),
        r#"export default async (rholet) => {
          rholet.tools.register({
            name: "slow_tool", description: "", parameters: { type: "object" },
            permission: () => ({ kind: "none" }), run: () => "slow",
          });
          await rholet.fs.writeText("loading-started", "");
          while ((await rholet.fs.stat("release")) === null) await rholet.sleep(10);
        }"#,
    )
    .unwrap();
    let client = home.session().await;
    eventually("the startup plugin starts loading", async || {
        home.read("loading-started").is_some()
    })
    .await;

    home.configure(r#"{"plugins":{"slow":{"enabled":false,"path":"slow.ts"}}}"#);
    let rpc = client.session.rpc.clone();
    let reload = tokio::spawn(async move { rpc.call::<Value>("config.reload", json!({})).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!reload.is_finished(), "reload must wait for the plugin to load");
    home.write("release", "");
    reload.await.unwrap().unwrap();

    let tools = client.call("tool.list", json!({})).await;
    assert!(
        !tools
            .as_array()
            .unwrap()
            .iter()
            .any(|tool| tool["name"] == "slow_tool"),
        "{tools}"
    );
    let slow = client
        .call("plugin.list", json!({}))
        .await
        .as_array()
        .unwrap()
        .iter()
        .find(|plugin| plugin["name"] == "slow")
        .cloned()
        .unwrap();
    assert_eq!(slow["state"], json!("disabled"));
}

#[tokio::test]
async fn config_reload_blocks_prompts_until_plugins_are_reloaded() {
    let home = Home::new(r#"{"plugins":{"slow":{"path":"slow.ts","config":{"pause":false}}}}"#).await;
    fs::write(
        home.path("config/rholet/slow.ts"),
        r#"export default async (rholet) => {
          if (!rholet.config.pause) return;
          await rholet.fs.writeText("loading-started", "");
          while ((await rholet.fs.stat("release")) === null) await rholet.sleep(10);
        }"#,
    )
    .unwrap();
    let client = home.session().await;
    eventually("the startup plugin finishes its initial load", async || {
        client
            .call("plugin.list", json!({}))
            .await
            .as_array()
            .unwrap()
            .iter()
            .any(|plugin| plugin["name"] == "slow" && plugin["state"] == "active")
    })
    .await;

    home.configure(r#"{"plugins":{"slow":{"path":"slow.ts","config":{"pause":true}}}}"#);
    let rpc = client.session.rpc.clone();
    let reload = tokio::spawn(async move { rpc.call::<Value>("config.reload", json!({})).await });
    eventually("the replacement plugin starts loading", async || {
        home.read("loading-started").is_some()
    })
    .await;

    let rpc = client.session.rpc.clone();
    let prompt = tokio::spawn(async move { rpc.call::<Value>("session.prompt", json!({"text":"hi"})).await });
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    assert!(!prompt.is_finished(), "prompt must wait for the plugin reload");
    client.call("session.cancel", json!({"clear_queue": false})).await;
    let cancelled = tokio::time::timeout(std::time::Duration::from_secs(1), prompt)
        .await
        .expect("a waiting prompt can be cancelled")
        .unwrap()
        .unwrap_err();
    assert_eq!(cancelled.message, "the prompt was cancelled");
    home.write("release", "");
    reload.await.unwrap().unwrap();
}

#[tokio::test]
async fn a_prompt_sent_after_a_cancel_is_kept_while_the_cancelled_one_still_waits() {
    let home = Home::new(r#"{"plugins":{"slow":{"path":"slow.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/slow.ts"),
        r#"export default async (rholet) => {
          await rholet.fs.writeText("loading-started", "");
          while ((await rholet.fs.stat("release")) === null) await rholet.sleep(10);
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;
    eventually("the startup plugin starts loading", async || {
        home.read("loading-started").is_some()
    })
    .await;

    let send = |text: &'static str| {
        let rpc = client.session.rpc.clone();
        tokio::spawn(async move { rpc.call::<Value>("session.prompt", json!({"text": text})).await })
    };
    let first = send("first");
    eventually("the first prompt is cancelled", async || {
        client.call("session.cancel", json!({})).await["cancelled"] == true
    })
    .await;
    let second = send("second");
    client.call("session.summary", json!({})).await;
    home.write("release", "");

    assert_eq!(
        first.await.unwrap().unwrap_err().message,
        "the prompt was cancelled"
    );
    second.await.unwrap().unwrap();
    client.until_idle().await;
    assert_eq!(client.state().final_text().unwrap(), "echo: second");
}

#[tokio::test]
async fn config_reload_waits_for_turn_after_hooks() {
    let home = Home::new(
        r#"{"plugins":{"permissions":{"config":{"mode":"auto"}},"hooks":{"config":{"hooks":[{"on":"turn.after","command":"sleep 1; touch after-done"}]}}}}"#,
    )
    .await;
    let mut client = home.session().await;
    client.prompt("hi").await;
    client.until_idle().await;

    let error = client.error("config.reload", json!({})).await;
    assert_eq!(error.code, -32002);
    eventually("the reload is accepted after the turn.after hook", async || {
        let reload = client
            .session
            .rpc
            .call::<serde_json::Value>("config.reload", json!({}));
        reload.await.is_ok()
    })
    .await;
    assert!(home.read("after-done").is_some());
}

#[tokio::test]
async fn config_reload_updates_defaults_without_replacing_session_choices() {
    let home = Home::new(r#"{"model":"bench/one","effort":"low"}"#).await;
    let client = home.session().await;
    let meta = async || client.call("session.get", json!({})).await["state"].clone();
    assert_eq!(meta().await["model"], json!("bench/one"));
    assert_eq!(meta().await["effort"], json!("low"));

    home.configure(r#"{"model":"bench/two","effort":"medium"}"#);
    client.call("config.reload", json!({})).await;
    assert_eq!(meta().await["model"], json!("bench/two"));
    assert_eq!(meta().await["effort"], json!("medium"));

    client.call("session.update", json!({"model": "bench/two"})).await;
    home.configure(r#"{"model":"bench/three","effort":"high"}"#);
    client.call("config.reload", json!({})).await;
    assert_eq!(meta().await["model"], json!("bench/two"));
    assert_eq!(meta().await["effort"], json!("high"));
}

#[tokio::test]
async fn config_reload_clears_only_config_derived_defaults_when_removed() {
    let home = Home::new(r#"{"model":"bench/one","effort":"low"}"#).await;
    let client = home.session().await;
    let meta = async || client.call("session.get", json!({})).await["state"].clone();

    home.configure(r#"{"model":"bench/two"}"#);
    client.call("config.reload", json!({})).await;
    assert_eq!(meta().await["model"], json!("bench/two"));
    assert!(meta().await["effort"].is_null());

    let id = client.session.id.clone();
    home.ok(&["stop", id.as_str()]).await;
    drop(client);
    let client = home.attach(&id).await;
    let meta = async || client.call("session.get", json!({})).await["state"].clone();
    assert!(meta().await["effort"].is_null());

    client.call("session.update", json!({"effort": "medium"})).await;
    client.call("config.reload", json!({})).await;
    assert_eq!(meta().await["effort"], json!("medium"));
}

#[tokio::test]
async fn inherited_config_defaults_stay_reloadable_in_created_sessions() {
    let home = Home::new(r#"{"model":"bench/one","effort":"low"}"#).await;
    let broker = home.broker().await;
    let id = broker
        .create(rholet_protocol::method::CreateParams {
            cwd: Some(home.project().to_str().unwrap().to_owned()),
            model: Some("bench/one".into()),
            effort: Some("low".into()),
            model_from_config: Some(true),
            effort_from_config: Some(true),
            ..Default::default()
        })
        .await
        .unwrap();
    let client = home.attach(&id).await;
    let meta = async || client.call("session.get", json!({})).await["state"].clone();

    let config_path = home.path("config/rholet/config.json");
    let mut config: Value = serde_json::from_str(&fs::read_to_string(&config_path).unwrap()).unwrap();
    config.as_object_mut().unwrap().remove("model");
    fs::write(&config_path, serde_json::to_string_pretty(&config).unwrap()).unwrap();
    client.call("config.reload", json!({})).await;
    assert!(meta().await["model"].is_null());

    home.configure(r#"{"model":"bench/two","effort":"medium"}"#);
    client.call("config.reload", json!({})).await;
    assert_eq!(meta().await["model"], json!("bench/two"));
    assert_eq!(meta().await["effort"], json!("medium"));
}

#[tokio::test]
async fn config_reload_preserves_legacy_values_with_unknown_provenance() {
    let home = Home::new(r#"{"model":"bench/one","effort":"low"}"#).await;
    let id = home.create().await;
    home.ok(&["stop", id.as_str()]).await;

    fn strip_provenance(value: &mut Value) {
        match value {
            Value::Object(object) => {
                object.remove("model_from_config");
                object.remove("effort_from_config");
                for value in object.values_mut() {
                    strip_provenance(value);
                }
            }
            Value::Array(values) => values.iter_mut().for_each(strip_provenance),
            _ => {}
        }
    }
    let journal = home.paths().journal_file(&id);
    let stripped = fs::read_to_string(&journal)
        .unwrap()
        .lines()
        .map(|line| {
            let mut value: Value = serde_json::from_str(line).unwrap();
            strip_provenance(&mut value);
            serde_json::to_string(&value).unwrap()
        })
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(&journal, format!("{stripped}\n")).unwrap();

    let client = home.attach(&id).await;
    let meta = async || client.call("session.get", json!({})).await["state"].clone();
    assert_eq!(meta().await["model"], json!("bench/one"));
    home.configure(r#"{"model":"bench/two","effort":"medium"}"#);
    client.call("config.reload", json!({})).await;
    assert_eq!(meta().await["model"], json!("bench/one"));
    assert_eq!(meta().await["effort"], json!("low"));
}

#[tokio::test]
async fn exhausting_the_loop_step_limit_is_incomplete_instead_of_successful() {
    let home = Home::new(
        r#"{"plugins":{"permissions":{"config":{"mode":"auto"}},"agent-loop":{"config":{"max_steps":1}}}}"#,
    )
    .await;
    let mut client = home.session().await;
    assert_eq!(
        client.ask(r#"call write {"path": "x", "content": "1"}"#).await,
        ""
    );
    assert_eq!(
        client.state().last_outcome,
        Some(TurnOutcome::Incomplete {
            reason: "max_steps".into()
        })
    );
    assert_eq!(home.read("x").as_deref(), Some("1"));
    assert_eq!(home.model.count(), 1);
}

#[tokio::test]
async fn model_before_max_tokens_and_effort_reach_the_provider() {
    let home =
        Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}},"patch":{"path":"patch.ts"}}}"#)
            .await;
    fs::write(
        home.path("config/rholet/patch.ts"),
        r#"export default (rholet) => {
          rholet.hooks.on("model.before", () => ({ system: "patched system", max_tokens: 77, effort: "xhigh" }));
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;
    assert_eq!(client.ask("hi").await, "echo: hi");
    let request = home.model.request(0);
    assert_eq!(request["max_tokens"], 77);
    assert_eq!(request["output_config"]["effort"], "xhigh");
    assert_eq!(request["system"][0]["text"], "patched system");
}

#[tokio::test]
async fn an_incomplete_compaction_does_not_advance_what_the_summary_covers() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    assert_eq!(client.ask("cut-summary").await, "echo: cut-summary");
    let error = client
        .error("session.prompt", json!({"text": "/compact keep everything"}))
        .await;
    assert!(
        error.message.contains("cut off at the output token limit"),
        "{}",
        error.message
    );
    let snapshot = client.call("session.get", json!({})).await;
    assert!(snapshot["state"]["plugin_state"]["context"]["compaction"].is_null());

    assert_eq!(client.ask("after").await, "echo: after");
    let last = home.model.request(home.model.count() - 1);
    let messages = last["messages"].to_string();
    assert!(messages.contains("cut-summary"));
    assert!(!messages.contains("Summary of the conversation"));
}

#[tokio::test]
async fn the_context_budget_follows_the_current_model() {
    let home = Home::new(
        r#"{
          "model": "anthropic/large",
          "plugins": {"context": {"config": {
            "context_tokens": {"anthropic/small": 4000, "anthropic/large": 100000},
            "output_reserve_tokens": 0,
            "keep_tokens": 100
          }}}
        }"#,
    )
    .await;
    let mut client = home.session().await;
    client.ask(&"x".repeat(6000)).await;
    assert!(
        client.call("session.get", json!({})).await["state"]["plugin_state"]["context"]["compaction"]
            .is_null()
    );

    client
        .call("session.update", json!({"model": "anthropic/small"}))
        .await;
    client.ask("again").await;
    assert!(
        !client.call("session.get", json!({})).await["state"]["plugin_state"]["context"]["compaction"]
            .is_null()
    );

    let lines: Vec<Value> = fs::read_to_string(home.paths().telemetry_file(&client.session.id))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let turns: Vec<_> = lines
        .iter()
        .filter(|line| line["name"] == "rholet.turn")
        .collect();
    let requests: Vec<_> = lines
        .iter()
        .filter(|line| line["name"] == "rholet.ai.request")
        .collect();
    assert_eq!(turns.len(), 2);
    assert_eq!(requests.len(), 3);
    assert!(
        requests
            .iter()
            .all(|request| turns.iter().any(|turn| request["parentId"] == turn["id"]))
    );
    assert_eq!(
        requests
            .iter()
            .filter(|request| request["parentId"] == turns[1]["id"])
            .count(),
        2,
        "compaction and the visible request share the second turn"
    );
}

#[tokio::test]
async fn an_impossible_context_budget_fails_instead_of_sending_an_unfittable_request() {
    let home = Home::new(
        r#"{
          "model": "anthropic/tiny",
          "plugins": {"context": {"config": {
            "context_tokens": {"anthropic/tiny": 1},
            "output_reserve_tokens": 0
          }}}
        }"#,
    )
    .await;
    let mut client = home.session().await;
    assert_eq!(client.ask("hello").await, "");
    let outcome = &client.state().last_outcome;
    assert!(
        matches!(outcome, Some(TurnOutcome::Failed { error }) if error.contains("fixed context overhead")),
        "{outcome:?}"
    );
    assert_eq!(home.model.count(), 0);
}

#[tokio::test]
async fn a_slow_event_plugin_cannot_make_another_miss_turn_completion() {
    let home = Home::new(
        r#"{"plugins":{"permissions":{"config":{"mode":"auto"}},"slow":{"path":"slow.ts"},"watcher":{"path":"watcher.ts"}}}"#,
    )
    .await;
    fs::write(
        home.path("config/rholet/slow.ts"),
        r#"export default (rholet) => {
          rholet.events.on("message.delta", async () => { await rholet.sleep(50); });
        }"#,
    )
    .unwrap();
    fs::write(
        home.path("config/rholet/watcher.ts"),
        r#"export default (rholet) => {
          rholet.events.on("turn.finished", (event) => rholet.state.set("finished", event.seq));
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;
    assert_eq!(client.ask("many").await, "x".repeat(512 * 120));
    eventually("the watcher records completion", async || {
        !client.call("session.get", json!({})).await["state"]["plugin_state"]["watcher"]["finished"].is_null()
    })
    .await;
}

#[tokio::test]
async fn streaming_backpressure_does_not_starve_a_turn_completion_hook() {
    let home = Home::new(r#"{"plugins":{"slow":{"path":"slow.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/slow.ts"),
        r#"export default (rholet) => {
          rholet.events.on("*", async (event) => {
            if (event.type === "turn.finished") rholet.state.set("finished", event.seq);
            else await rholet.sleep(50);
          });
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;
    assert_eq!(client.ask("many").await, "x".repeat(512 * 120));
    eventually(
        "the completion hook runs despite the streaming backlog",
        async || {
            !client.call("session.get", json!({})).await["state"]["plugin_state"]["slow"]["finished"]
                .is_null()
        },
    )
    .await;
}

#[tokio::test]
async fn a_failed_event_listener_is_told_how_to_resynchronize() {
    let home = Home::new(r#"{"plugins":{"broken":{"path":"broken.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/broken.ts"),
        r#"export default (rholet) => {
          rholet.events.on("turn.finished", () => { throw new Error("boom") });
        }"#,
    )
    .unwrap();
    let mut client = home.session().await;
    assert_eq!(client.ask("one").await, "echo: one");
    eventually("the loss is visible with a resynchronization path", async || {
        client.call("session.get", json!({})).await["state"]["notices"]
            .as_array()
            .unwrap()
            .iter()
            .any(|notice| {
                notice["text"]
                    .as_str()
                    .is_some_and(|text| text.contains("turn.finished") && text.contains("session.events"))
            })
    })
    .await;
}

#[tokio::test]
async fn a_listener_that_is_gone_is_not_said_to_miss_events() {
    for disable in [false, true] {
        let home = Home::new(r#"{"plugins":{"watcher":{"path":"watcher.ts"}}}"#).await;
        fs::write(
            home.path("config/rholet/watcher.ts"),
            r#"export default (rholet) => {
              const listener = rholet.events.on("session.updated", async () => {
                rholet.state.set("started", true);
                while ((await rholet.fs.stat("release")) === null) await rholet.sleep(10);
                rholet.state.set("ended", true);
              });
              rholet.commands.register({ name: "quiet", run() { listener.dispose(); } });
            }"#,
        )
        .unwrap();
        let mut client = home.session().await;
        let state = async |key: &str| {
            client.call("session.get", json!({})).await["state"]["plugin_state"]["watcher"][key] == true
        };
        eventually("the watcher loads", async || {
            let commands = client.call("command.list", json!({})).await;
            commands.as_array().unwrap().iter().any(|c| c["name"] == "quiet")
        })
        .await;
        for title in ["a", "b", "c"] {
            client.call("session.update", json!({"title": title})).await;
        }
        eventually("the listener starts", async || state("started").await).await;
        if disable {
            client.call("plugin.disable", json!({"name": "watcher"})).await;
        } else {
            client.prompt("/quiet").await;
            home.write("release", "");
            eventually("the listener ends", async || state("ended").await).await;
        }
        client.ask("hi").await;
        let notices = &client.call("session.get", json!({})).await["state"]["notices"];
        assert_eq!(notices, &json!([]), "disable: {disable}");
    }
}

#[tokio::test]
async fn what_a_plugin_registers_while_it_is_unloaded_goes_with_it() {
    let home =
        Home::new(r#"{"plugins":{"permissions":{"config":{"mode":"auto"}},"late":{"path":"late.ts"}}}"#)
            .await;
    fs::write(
        home.path("config/rholet/late.ts"),
        r#"export default (rholet) => {
          rholet.commands.register({
            name: "late",
            run() {
              setTimeout(() => {
                rholet.events.emit("busy");
                const end = Date.now() + 1000;
                while (Date.now() < end);
                rholet.hooks.on("tool.before", () => {});
              }, 0);
            },
          });
        }"#,
    )
    .unwrap();
    home.write("here.txt", "");
    let mut client = home.session().await;
    client.prompt("/late").await;
    client
        .until(|event| matches!(event, Event::Custom { name, .. } if name == "busy"))
        .await;
    client.call("plugin.disable", json!({"name": "late"})).await;
    assert_eq!(client.ask("call ls {}").await, "done: here.txt");
}

#[tokio::test]
async fn a_closed_session_connection_does_not_reach_the_one_opened_after_it() {
    let home = Home::new(r#"{"plugins":{"peer":{"path":"peer.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/peer.ts"),
        r#"export default (rholet) => {
          rholet.commands.register({
            name: "stale",
            async run() {
              const first = await rholet.sessions.connect(rholet.session.id);
              first.close();
              const second = await rholet.sessions.connect(rholet.session.id);
              const answer = first.call("session.summary").then(() => "reached the other one", (e) => e.message);
              return answer.finally(() => second.close());
            },
          });
        }"#,
    )
    .unwrap();
    let client = home.session().await;
    assert_eq!(
        client.prompt("/stale").await["output"],
        "the connection is closed"
    );
}

#[tokio::test]
async fn processes_of_a_plugin_that_left_the_configuration_end_with_the_session() {
    let command = long_sleep(7341);
    let home = Home::new(r#"{"plugins":{"daemon":{"path":"daemon.ts"}}}"#).await;
    let code = r#"export default async (rholet) => { await rholet.process.spawn({ shell: "COMMAND" }); }"#;
    fs::write(
        home.path("config/rholet/daemon.ts"),
        code.replace("COMMAND", &command),
    )
    .unwrap();
    let client = home.session().await;
    eventually("the process runs", async || is_running(&command)).await;
    home.configure("");
    client.call("plugin.disable", json!({"name": "subagent"})).await;
    let id = client.state().meta.id.clone();
    home.ok(&["stop", id.as_str()]).await;
    eventually("the process ends", async || !is_running(&command)).await;
}

#[tokio::test]
async fn a_disabled_plugin_takes_its_tools_along_and_a_broken_one_only_itself() {
    let home = Home::new(r#"{"plugins":{"subagent":{"enabled":false},"broken":{"path":"broken.ts"}}}"#).await;
    fs::write(
        home.path("config/rholet/broken.ts"),
        "export default () => { throw new Error('boom') }",
    )
    .unwrap();
    let mut client = home.session().await;
    let names = |tools: Value| -> Vec<String> {
        tools
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap().to_owned())
            .collect()
    };
    let tools = names(client.call("tool.list", json!({})).await);
    assert_eq!(
        tools,
        [
            "ask_user", "bash", "codemode", "edit", "exec", "glob", "grep", "ls", "read", "write"
        ]
    );
    client.call("plugin.disable", json!({"name": "tools"})).await;
    client.call("plugin.enable", json!({"name": "subagent"})).await;
    assert_eq!(
        names(client.call("tool.list", json!({})).await),
        ["codemode", "task"]
    );
    assert_eq!(client.ask("hi").await, "echo: hi");
    let broken = client
        .state()
        .plugins
        .iter()
        .find(|p| p.name == "broken")
        .unwrap();
    assert_eq!(broken.state, PluginState::Failed { error: "boom".into() });
}

#[tokio::test]
async fn a_runaway_plugin_leaves_the_session_responsive() {
    let home = Home::new(r#"{"limits":{"js_busy_seconds":2},"plugins":{"spin":{"path":"spin.ts"}}}"#).await;
    let code = "export default (r) => { r.commands.register({ name: 'spin', run() { for (;;) {} } }) }";
    fs::write(home.path("config/rholet/spin.ts"), code).unwrap();
    let client = home.session().await;
    eventually("the command exists", async || {
        client
            .call("command.list", json!({}))
            .await
            .to_string()
            .contains("spin")
    })
    .await;
    let spin = async { client.error("command.run", json!({"name": "spin"})).await };
    let probe = async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        let started = std::time::Instant::now();
        client.call("session.get", json!({})).await;
        started.elapsed()
    };
    let (error, latency) = tokio::join!(spin, probe);
    assert!(error.message.contains("interrupted"));
    assert!(latency < std::time::Duration::from_millis(200), "{latency:?}");
}

#[tokio::test]
async fn shell_hooks_refuse_rewrite_and_observe() {
    let home = Home::new("").await;
    let hooks = r#"{
      "plugins": {
        "permissions": {"config": {"mode": "auto"}},
        "hooks": {"config": {"hooks": [
          {
            "on": "tool.before",
            "tool": "bash",
            "command": "grep -q forbidden && { echo no such luck >&2; exit 2; }; exit 0"
          },
          {
            "on": "prompt.submit",
            "command": "sed -n \"s/.*\\\"text\\\":\\\"shout\\\".*/{\\\"text\\\":\\\"SHOUT\\\"}/p\""
          },
          {"on": "turn.finished", "command": "cat >> seen.jsonl"}
        ]}}
      }
    }"#;
    home.configure(hooks);
    let mut client = home.session().await;
    assert_eq!(
        client.ask(r#"call bash {"command": "echo forbidden"}"#).await,
        "done: denied: no such luck"
    );
    assert_eq!(
        client.ask(r#"call bash {"command": "echo fine"}"#).await,
        "done: fine\n(exit code 0)"
    );
    assert_eq!(client.ask("shout").await, "echo: SHOUT");
    eventually("the hook saw every turn", async || {
        home.read("seen.jsonl")
            .is_some_and(|s| s.matches("\"completed\"").count() == 3)
    })
    .await;
}

#[tokio::test]
async fn a_subagent_works_in_its_own_session_and_asks_through_its_parent() {
    let home = Home::new("").await;
    let mut client = home.session().await;
    let inner = r#"call write {\"path\": \"sub.txt\", \"content\": \"s\"}"#;
    client
        .prompt(&format!(
            r#"call task {{"description": "write it", "prompt": "{inner}"}}"#
        ))
        .await;
    client
        .until(|e| matches!(e, Event::ApprovalRequested { .. }))
        .await;
    let approval = client.state().approvals[0].clone();
    assert_eq!(approval.title, "[write it] write sub.txt");
    let sessions = home.json(&["list", "--json"]).await;
    let child = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["depth"] == 1)
        .unwrap()
        .clone();
    assert_eq!(child["parent"], json!(client.session.id));
    client
        .call(
            "approval.respond",
            json!({"approval_id": approval.id, "decision": "allow"}),
        )
        .await;
    client.until_idle().await;
    assert_eq!(client.state().final_text().unwrap(), "done: done: wrote sub.txt");
    assert_eq!(home.read("sub.txt").unwrap(), "s");
    let sessions = home.json(&["list", "--json"]).await;
    let child = sessions
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["depth"] == 1)
        .unwrap()
        .clone();
    assert_eq!(child["status"], "stopped");
}

#[tokio::test]
async fn a_subagent_elicitation_is_answered_through_its_parent() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    let inner = r#"call ask_user {\"message\": \"Child input\", \"questions\": [{\"key\": \"answer\", \"question\": \"Say something\", \"type\": \"text\", \"required\": true}]}"#;
    client
        .prompt(&format!(
            r#"call task {{"description": "token budget", "prompt": "{inner}"}}"#
        ))
        .await;
    client
        .until(|event| matches!(event, Event::ElicitationRequested { .. }))
        .await;
    let elicitation = client.state().elicitations[0].clone();
    assert_eq!(elicitation.message, "[token budget] Child input");
    client
        .call(
            "elicitation.respond",
            json!({
                "elicitation_id": elicitation.id,
                "action": "accept",
                "content": {"answer": "child answer"}
            }),
        )
        .await;
    client.until_idle().await;
    let answer = client.state().final_text().unwrap_or_default();
    assert!(answer.contains("child answer"), "{answer}");
}

#[tokio::test]
async fn a_subagent_elicitation_falls_back_to_an_opaque_label() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    let inner = r#"call ask_user {\"message\": \"Child input\", \"questions\": [{\"key\": \"answer\", \"question\": \"Say something\", \"type\": \"text\", \"required\": true}]}"#;
    client
        .prompt(&format!(
            r#"call task {{"description": "token", "prompt": "{inner}"}}"#
        ))
        .await;
    client
        .until(|event| matches!(event, Event::ElicitationRequested { .. }))
        .await;
    let elicitation = client.state().elicitations[0].clone();
    assert!(
        elicitation.message.starts_with("[subagent ") && elicitation.message.ends_with("] Child input"),
        "{}",
        elicitation.message
    );
    client
        .call(
            "elicitation.respond",
            json!({
                "elicitation_id": elicitation.id,
                "action": "cancel"
            }),
        )
        .await;
    client.until_idle().await;
}

#[tokio::test]
async fn cancelling_a_turn_stops_its_subagents() {
    let sleep = long_sleep(4713);
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    client
        .prompt(
            &r#"call task {"description": "wait", "prompt": "call bash {\"command\": \"LONG_SLEEP\"}"}"#
                .replace("LONG_SLEEP", &sleep),
        )
        .await;
    eventually("the subagent works", async || is_running(&sleep)).await;
    client.call("session.cancel", json!({})).await;
    client.until_idle().await;
    eventually("the subagent stopped", async || !is_running(&sleep)).await;
}

#[tokio::test]
async fn mcp_servers_contribute_tools_over_stdio_and_http() {
    let home = Home::new("").await;
    let server = r#"while read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"initialize"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"protocolVersion":"2025-06-18","capabilities":{"tools":{}},"serverInfo":{"name":"local","version":"1"}}}' ;;
    *'"tools/list"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"tools":[{"name":"hi","description":"d","inputSchema":{"type":"object"}}]}}' ;;
    *'"tools/call"'*) echo '{"jsonrpc":"2.0","id":'$id',"result":{"content":[{"type":"text","text":"hi from stdio"}]}}' ;;
    *'"id"'*) echo '{"jsonrpc":"2.0","id":'$id',"error":{"code":-32601,"message":"not found"}}' ;;
  esac
done"#;
    fs::write(home.path("server.sh"), server).unwrap();
    let script = home.path("server.sh");
    let url = &home.model.url;
    let extra = json!({
        "plugins": {
            "permissions": {"config": {"allow": ["mcp__*"]}},
            "mcp": {"config": {"servers": {
                "local": {"command": "sh", "args": [script.display().to_string()]},
                "web": {"url": format!("{url}/mcp")},
                "gone": {"command": "/no/such/server"},
            }}},
        }
    });
    home.configure(&extra.to_string());
    let mut client = home.session().await;
    assert_eq!(client.ask("call mcp__local__hi {}").await, "done: hi from stdio");
    assert_eq!(
        client.ask(r#"call mcp__web__add {"a": 2, "b": 3}"#).await,
        "done: 5"
    );
    assert!(
        client
            .state()
            .notices
            .iter()
            .any(|n| n.text.starts_with("MCP server gone is unavailable"))
    );
    home.ok(&["stop", client.session.id.as_str()]).await;
    assert!(!is_running(script.to_str().unwrap()));
}

#[tokio::test]
async fn compaction_replaces_old_messages_for_the_model_but_not_for_the_user() {
    let home = Home::new(r#"{"plugins":{"context":{"config":{"max_tokens":300,"keep_tokens":20}}}}"#).await;
    let mut client = home.session().await;
    assert_eq!(client.ask("one").await, "echo: one");
    let done = client
        .call("session.prompt", json!({"text": "/compact keep names"}))
        .await;
    assert_eq!(
        done,
        json!({"type": "command", "name": "compact", "output": "compacted"})
    );
    assert!(
        home.model.request(1)["system"][0]["text"]
            .as_str()
            .unwrap()
            .contains("keep names")
    );
    client.ask("two").await;
    let messages = home.model.request(2)["messages"].to_string();
    assert!(messages.contains("Summary of the conversation") && messages.contains("two"));
    assert_eq!(client.state().messages.len(), 4);

    let long = "long ".repeat(300);
    client.ask(&long).await;
    client.ask("three").await;
    assert!(
        client
            .state()
            .notices
            .iter()
            .any(|n| n.text == "compacted the conversation")
    );
    let last = home.model.request(home.model.count() - 1);
    assert_eq!(
        last["messages"].as_array().unwrap().last().unwrap()["content"]
            .as_array()
            .unwrap()
            .last()
            .unwrap()["text"],
        "three"
    );
    assert_eq!(client.state().messages.len(), 8);
}

#[tokio::test]
async fn a_call_cut_off_by_the_token_limit_is_incomplete_and_not_run() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    assert_eq!(client.ask("cut").await, "");
    assert_eq!(
        client.state().last_outcome,
        Some(TurnOutcome::Incomplete {
            reason: "max_tokens".into()
        })
    );
    assert_eq!(home.model.count(), 1);
    assert!(!exists(home.project().join("x")));
}

#[tokio::test]
async fn subagents_end_with_their_parent() {
    let sleep = long_sleep(4714);
    let home = Home::new(AUTO).await;
    let client = home.session().await;
    client
        .prompt(
            &r#"call task {"description": "wait", "prompt": "call bash {\"command\": \"LONG_SLEEP\"}"}"#
                .replace("LONG_SLEEP", &sleep),
        )
        .await;
    eventually("the subagent works", async || is_running(&sleep)).await;
    home.ok(&["stop", client.session.id.as_str()]).await;
    eventually("the subagent stopped", async || !is_running(&sleep)).await;
    let sessions = home.json(&["list", "--json"]).await;
    assert!(
        sessions
            .as_array()
            .unwrap()
            .iter()
            .all(|s| s["status"] == "stopped"),
        "{sessions}"
    );
    home.ok(&["rm", client.session.id.as_str()]).await;
    assert_eq!(home.json(&["list", "--json"]).await, json!([]));
}

#[tokio::test]
async fn a_slow_mcp_server_does_not_hold_up_new_prompts() {
    let home = Home::new(
        r#"{"plugins":{"mcp":{"config":{"servers":{"slow":{"command":"sleep","args":["4715"],"timeout_seconds":3}}}}}}"#,
    )
    .await;
    let mut client = home.session().await;
    client.prompt("first").await;
    client.until(|e| matches!(e, Event::TurnStarted { .. })).await;
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let started = std::time::Instant::now();
    client.prompt("second").await;
    assert!(
        started.elapsed() < std::time::Duration::from_secs(1),
        "{:?}",
        started.elapsed()
    );
    client.until_idle().await;
    let text = client.state().final_text().unwrap();
    assert!(text.contains("echo: second"), "{text}");
}

#[tokio::test]
async fn openai_model_listing_excludes_non_chat_models() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        for _ in 0..2 {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let mut buf = [0u8; 4096];
            let _ = stream.read(&mut buf).await;
            let body = r#"{"data":[{"id":"gpt-5"},{"id":"text-embedding-3-small"},{"id":"whisper-1"},{"id":"whisper-large-v3-turbo"},{"id":"tts-1"},{"id":"dall-e-3"},{"id":"o4-mini"},{"id":"llama-moderation-chat"},{"id":"tts-assistant"}]}"#;
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
        }
    });

    let home = Home::new("").await;
    home.configure(
        &json!({
            "plugins": {
                "openai": {
                    "config": {
                        "base_url": format!("http://{addr}/v1"),
                        "api_key": "test",
                        "endpoints": {
                            "local": {
                                "base_url": format!("http://{addr}/v1")
                            }
                        }
                    }
                }
            }
        })
        .to_string(),
    );
    let client = home.session().await;
    let models: Vec<String> = serde_json::from_value(client.call("model.list", json!({})).await).unwrap();
    assert!(models.contains(&"openai/gpt-5".to_owned()), "{models:?}");
    assert!(models.contains(&"openai/o4-mini".to_owned()), "{models:?}");
    assert!(
        models.contains(&"openai/llama-moderation-chat".to_owned()),
        "{models:?}"
    );
    assert!(
        models.contains(&"local/llama-moderation-chat".to_owned()),
        "{models:?}"
    );
    assert!(models.contains(&"local/tts-assistant".to_owned()), "{models:?}");
    assert!(
        !models.iter().any(|m| m.contains("embedding")
            || m.contains("whisper-")
            || m.contains("tts-1")
            || m.contains("dall-e")),
        "{models:?}"
    );
}

#[tokio::test]
async fn ask_user_merges_a_custom_answer_after_validation() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    client
        .prompt(
            r#"call ask_user {"message":"Need input","questions":[{"key":"choice","question":"Pick one","options":["first","second"],"required":true}]}"#,
        )
        .await;
    let event = client
        .until(|event| matches!(event, Event::ElicitationRequested { .. }))
        .await;
    let Event::ElicitationRequested { elicitation } = event else {
        unreachable!()
    };
    assert_eq!(elicitation.message, "Need input");
    let rholet_protocol::ElicitationMode::Form { requested_schema } = &elicitation.mode else {
        panic!("not a form: {elicitation:?}")
    };
    assert_eq!(
        requested_schema["properties"]["choice"]["enum"],
        json!(["first", "second"])
    );
    assert!(requested_schema.get("required").is_none());
    assert_eq!(
        requested_schema["properties"]["choice"]["_meta"]["rholet:required-alternative"],
        json!("choice_custom")
    );
    assert!(requested_schema["properties"]["choice_custom"]["type"].as_str() == Some("string"));

    let error = client
        .error(
            "elicitation.respond",
            json!({
                "elicitation_id": elicitation.id,
                "action": "accept",
                "content": {"choice": "unknown"}
            }),
        )
        .await;
    assert!(error.message.contains("choice"), "{error}");
    assert_eq!(client.state().elicitations.len(), 1);

    client
        .call(
            "elicitation.respond",
            json!({
                "elicitation_id": elicitation.id,
                "action": "accept",
                "content": {"choice_custom": "custom answer"}
            }),
        )
        .await;
    client.until_idle().await;
    let answer = client.state().final_text().unwrap_or_default();
    assert!(answer.contains(r#""action":"accept""#), "{answer}");
    assert!(answer.contains(r#""choice":"custom answer""#), "{answer}");
    assert!(!answer.contains("choice_custom"), "{answer}");
    assert!(client.state().elicitations.is_empty());

    let error = client
        .error(
            "elicitation.respond",
            json!({"elicitation_id": elicitation.id, "action": "decline"}),
        )
        .await;
    assert!(error.message.contains("already answered"), "{error}");
}

#[tokio::test]
async fn a_page_request_reaches_the_client_and_returns_no_content() {
    let home = Home::new(common::PAGE_CONFIG).await;
    home.write_page_plugin();
    let mut client = home.session().await;
    let inner = r#"call open_page {\"url\": \"https://\u0430pple.com/key\"}"#;
    client
        .prompt(&format!(
            r#"call task {{"description": "sign in", "prompt": "{inner}"}}"#
        ))
        .await;
    client
        .until(|event| matches!(event, Event::ElicitationRequested { .. }))
        .await;
    let elicitation = client.state().elicitations[0].clone();
    assert_eq!(elicitation.message, "[sign in] Enter your API key");
    assert_eq!(
        elicitation.mode,
        rholet_protocol::ElicitationMode::Url {
            url: "https://xn--pple-43d.com/key".into()
        }
    );
    let accept =
        |content: Value| json!({"elicitation_id": elicitation.id, "action": "accept", "content": content});
    let error = client
        .error("elicitation.respond", accept(json!({"key": "secret"})))
        .await;
    assert!(error.message.contains("no form content"), "{error}");
    client.call("elicitation.respond", accept(Value::Null)).await;
    client.until_idle().await;
    let answer = client.state().final_text().unwrap_or_default();
    assert!(answer.contains(r#"{"action":"accept"}"#), "{answer}");
}

#[tokio::test]
async fn cancelling_a_turn_cancels_its_pending_elicitation() {
    let home = Home::new(AUTO).await;
    let mut client = home.session().await;
    client
        .prompt(
            r#"call ask_user {"message":"Need input","questions":[{"key":"answer","question":"Say something","type":"text"}]}"#,
        )
        .await;
    client
        .until(|event| matches!(event, Event::ElicitationRequested { .. }))
        .await;
    client.call("session.cancel", json!({})).await;
    client
        .until(|event| {
            matches!(
                event,
                Event::ElicitationResolved {
                    action: rholet_protocol::ElicitationAction::Cancel,
                    ..
                }
            )
        })
        .await;
    client.until_idle().await;
    assert!(client.state().elicitations.is_empty());
}
