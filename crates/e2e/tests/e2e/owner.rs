//! Guarantee 8: if the owner dies the box loses its way out, its claim
//! stays unclean until `box down`, and the leftover can be removed.

use e2e::{
    Answer, COMMAND, Client, Fixture, Held, Leftover, Project, TestEnv, base_image, box_name,
    hold_maintenance, json_lines, run, spawn,
};
use serde_json::json;

#[test]
fn losing_the_owner_fails_closed() {
    // Sabotage (not run): skip `remove_orphan` in core/box.rs's `down`. The
    // other root then still lists the leftover. Sabotage (run):
    // in core/ownership.rs's `Claim::prepare`, retire an old record again
    // instead of refusing, and drop the record check before it in
    // core/box.rs's `take_claim`. The restart then comes ready. The other root
    // seeing the owner alive before the kill, and the name coming up again
    // after `box down`, are the positive controls.
    let image = base_image();
    let env = TestEnv::new("owner");
    // A second state root, created before the hold below.
    let other = TestEnv::new("owner-other");
    let name = box_name("owner");
    let fixture = Fixture::new(Answer::Hold);
    let spec = json!({
        "name": name,
        "image": image,
        "egress": { "routes": { "fixture.internal": fixture.route() } },
    });
    let up = env.up(&spec);

    // The box's way out is open: a request through its proxy reaches the
    // host fixture, which holds it.
    let mut held = spawn(
        env.command()
            .args(["box", "exec", &name, "--", "curl", "-sS", "-o", "/dev/null"])
            .arg("http://fixture.internal/"),
    );
    assert_eq!(fixture.held(), Held::Arrived);

    // Control: before the kill the other root sees the owner alive.
    let run_id = up.ready()["run_id"].as_str().expect("run_id").to_string();
    let owner = json!(up.pid());
    let listed = other.listed(&run_id);
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(
        (&listed[0]["owner"], &listed[0]["owner_alive"]),
        (&owner, &json!(true)),
        "{}",
        listed[0]
    );

    let hold = hold_maintenance();
    let leftover = up.kill_owner();

    // The box loses its way out with its owner: the held request's
    // connection closes, on macOS too, where nothing outside the binary
    // shows the VM end. Sabotage (not run): run the proxy in a process
    // that outlives the owner; the connection then stays open and
    // `held` panics after COMMAND.
    assert_eq!(fixture.held(), Held::Closed);
    let _ = held.kill();
    let _ = held.wait();

    // Another state root sees the owner dead and the box unclean.
    // Sabotage (not run): in cli/boxes.rs's `list`, set `owner_alive` true.
    // The other root then lists the owner alive and the box `running`.
    let listed = other.listed(leftover.run_id());
    assert_eq!(listed.len(), 1, "{listed:?}");
    assert_eq!(
        (
            &listed[0]["name"],
            &listed[0]["owner"],
            &listed[0]["owner_alive"],
            &listed[0]["state"]
        ),
        (
            &json!(name),
            &json!(leftover.owner()),
            &json!(false),
            &json!("unclean")
        ),
        "{}",
        listed[0]
    );
    // A restart of the name is refused until `box down`.
    match env.start(&spec) {
        Ok(up) => panic!("came ready over an unclean claim: {}", up.ready()),
        Err(line) => assert_eq!(
            (&line["event"], &line["reason"]),
            (&json!("refused"), &json!("name-in-use")),
            "{line}"
        ),
    }
    // `box down` removes the leftover, from the other root too.
    let down = run(other.command().args(["box", "down", &name]), COMMAND);
    assert_eq!(down.code, 0, "{down:?}");
    assert!(other.listed(leftover.run_id()).is_empty());
    drop(hold);
    drop(leftover);

    // The name is reusable.
    drop(env.up(&spec));

    project_client_exits_125(&env);
}

fn project_client_exits_125(env: &TestEnv) {
    let project = Project::new(env, "project");
    let config = project.config();
    let id = config["project"]["name"].as_str().expect("project name");

    let client =
        Client::spawn(project.command(&["--", "sh", "-c", "echo started; exec sleep 600"]));
    assert_eq!(client.line(), "started", "the session");

    // The one box labeled with this project's id; its owner is detached.
    let label = format!("dev.pinfold.project={id}");
    let listed = run(
        env.command().args(["box", "list", "--label", &label]),
        COMMAND,
    );
    let listed = json_lines(&listed.stdout);
    assert_eq!(listed.len(), 1, "boxes of project {id}: {listed:?}");
    let leftover = Leftover::kill_listed(env, &listed[0]);

    // `finish` closes stdin, which `sleep` never reads.
    assert_eq!(client.finish(), 125, "the client after its owner's SIGKILL");
    drop(leftover);
}
