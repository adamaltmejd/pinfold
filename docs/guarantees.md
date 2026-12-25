# Guarantees

Each guarantee maps 1:1 to a test in `crates/e2e/tests/e2e/*.rs`, with its
positive control in the same run. Row numbers are stable (gaps are cut rows);
each test's sabotage lives in its comment. See
[ARCHITECTURE.md](ARCHITECTURE.md) and `AGENTS.md` for testing policy.

<a id="g1"></a>
### G1 — No network but loopback

- **Test:** `crates/e2e/tests/e2e/network.rs::box_has_no_network_but_loopback`
- **Contract:** The box has no interface but loopback. Its only way out is its
  own proxy; without `egress` it has none.
- **Scenario:**
  - In a box with a route, only `lo` exists and the documentation address
    `192.0.2.1` is unreachable.
  - A box without `egress` connects to the proxy's port and is refused.
  - Vsock connections to CID 2 on every port from 1 to 4096 are reset at once,
    not timed out: all of them in the box without `egress`, and all but `3128`
    in the box with a route.
- **Positive control:**
  - The same image with a route reaches the host fixture through the proxy; in
    that box, CID 2 port `3128` reaches the proxy.

<a id="g2"></a>
### G2 — Only allowlisted hosts get through

- **Test:** `crates/e2e/tests/e2e/network.rs::only_allowlisted_hosts_get_through`
- **Contract:** The proxy lets out only allowlisted names, never an IP literal
  or a name resolving to a refused address ([spec/proxy.md](spec/proxy.md)). A
  route reaches exactly its one host service, and its log line names the method,
  the path without its query, and the upstream status. The proxy answers
  `Expect: 100-continue` itself and refuses any other expectation. It forwards
  HTTP/1.1 `Transfer-Encoding: chunked` request bodies cleanly and refuses
  ambiguous framing. A refusal's response names the reason its log line records.
  An `egress.allow` entry ending in `.` is refused `spec`, as is a suffix entry
  with an `xn--` label.
- **Scenario:**
  - A spec allowing `.com.`, and one allowing `.foo.XN--p1ai`, is each refused
    `spec`, naming the entry.
  - `localhost` and the host's own address are put on the allowlist and
    requested; each gets `403`, logged `loopback` and `ip literal`.
  - A `CONNECT` to an allowlisted name whose `ClientHello` SNI names another
    host is accepted, then refused and logged `sni mismatch`.
  - `example.com` gets `403` logged `not allowlisted`, over `CONNECT` and over
    plain HTTP whose `Host` header names `api.github.com`.
  - For each of these `403`s, the `Proxy-Status` `details` curl sees in the box
    equals the logged reason.
  - A `POST` to the route with `Expect: 100-continue`, from a curl that waits
    longer for `100 Continue` than its own bound, reaches a second host fixture
    that answers `200` only to the body the box sent, and that fixture receives
    no `Expect`.
  - A request with another expectation in an `Expect` field between two
    `100-continue` ones gets `417` logged `expectation unsupported`, whose
    `Proxy-Status` `details` equals that reason, and reaches no fixture.
  - A chunked `POST` to that second fixture answers `200` with the body
    delivered, while a request carrying both `Transfer-Encoding: chunked` and
    `Content-Length` gets `400` logged `ambiguous framing` and reaches no
    fixture.
- **Positive control:**
  - The same spec without the invalid `.com.` / `.foo.XN--p1ai` entry comes
    ready.
  - In the same box, `api.github.com` answers, including over plain HTTP with a
    `Host` header naming `example.com`, and a route reaches the host fixture
    with the `Host` header rewritten; its log line names the method, the path
    without its query, and the upstream status.

<a id="g5"></a>
### G5 — Nothing can gain privileges

- **Test:** `crates/e2e/tests/e2e/privilege.rs::nothing_can_gain_privileges`
- **Contract:** Box work runs as the host uid with no capabilities and cannot
  regain privileges, in a VM with its own kernel.
- **Scenario:**
  - In a box on the built-in `base` image, a grandchild of an exec'd command
    (fork then exec) has the host uid, every capability set empty, and
    `NoNewPrivs` `1`.
  - The grandchild's `unshare -U` fails with `ENOSPC`.
  - The box's root is not writable, and its `/tmp` is writable.
  - PID 1 keeps only `CAP_SYS_ADMIN` and `CAP_SYS_TIME` and has `NoNewPrivs` `1`
    in `/proc/1/status`, read through `box exec`.
  - The exec service runs as the host uid with every capability set empty.
  - Two boxes report different `/proc/sys/kernel/random/boot_id` values, proving
    each box boots its own kernel.
- **Positive control:**
  - A plain child runs in the same box, and the grandchild's `unshare(0)`
    succeeds.

<a id="g8"></a>
### G8 — Losing the owner fails closed

- **Test:** `crates/e2e/tests/e2e/owner.rs::losing_the_owner_fails_closed`
- **Contract:** If the owner dies, the box loses its way out. Its claim stays
  unclean, refusing its name, until `box down` retires it once the VM is gone.
- **Scenario:**
  - A request through the box's route reaches a host fixture that holds it open.
  - `SIGKILL` of `box up` closes that connection.
  - Another state root sees the owner dead and the box `unclean`; restarting the
    name is refused `name-in-use`.
  - `box down` from that other root retires the claim, and the name becomes reusable.
  - `SIGKILL` of a detached project owner while a session runs makes the client
    exit `125`.
- **Positive control:**
  - Before the kill, another state root lists the owner alive.

<a id="g11"></a>
### G11 — Disks persist and attach exclusively

- **Test:** `crates/e2e/tests/e2e/disk.rs::disks_persist_and_attach_exclusively`
- **Contract:** A disk outlives its box, and keeps every completed write when box
  work kills the box's own exec service. One box at a time writes it, and a disk
  left unclean is not read until a writable run recovers it. A disk a running
  VM holds is never removed or resized, whatever the claims say. Space box
  work deletes returns to the host while the box runs. A box pauses before the
  host volume with its disks is full, when its writes would be lost, and
  stopping it while paused keeps its completed writes. Offline `disk resize`
  grows only an unattached, clean disk and never shrinks it.
- **Scenario:**
  - Two writable `up`s race for one new disk: exactly one runs, and the other is
    refused `disk-in-use`.
  - After the writer's owner is `SIGKILL`ed, a read-only attachment is refused
    `disk-in-use` while the dead box's claim stands.
  - Once `box down` retires the claim, the same read-only attachment is refused
    `disk-unclean` until a writable run ends.
  - `disk rm` and `disk resize` are refused `disk-in-use` while the dead box's
    claim stands, and `disk resize` is refused `disk-unclean` after `box down`.
  - With a running box's lock and owner record gone, `disk rm` and `disk resize`
    of its disk, attached writable or read-only, are still refused
    `disk-in-use`, and the image stays.
  - The writable run that recovers the disk appends to a file without a sync and
    kills every process it can signal, which ends the box as `exited`. The next
    writable run reads the append.
  - That next run writes a 256 MiB file and deletes it; while the box still
    runs, the image's allocated bytes on the host fall by at least 240 MiB.
  - After that run and an offline `disk resize` from `1G` to `2G`, shrinking
    back from `2G` to `1G` is refused `spec`.
  - After the last box, `disk rm` removes the image file.
  - With the state root on a small volume and 4 GiB free there, a box holds a
    new command back. Filled again, the paused box stops clean, and the next box
    reads the last write, which was never synced; the command held back then
    never ran.
- **Positive control:**
  - A file one box writes is read by the next box that attaches the disk.
  - After that run and an offline `disk resize` from `1G` to `2G`, the
    read-only box reads the file on a `>1.5 GiB` filesystem.
  - The image grew by at least 240 MiB when the 256 MiB file was written.
  - The first command held back completes once space is back.

<a id="g15"></a>
### G15 — Cleanup removes only what pinfold made, and never a live project

- **Test:** `crates/e2e/tests/e2e/clean.rs::cleanup_removes_only_pinfolds_garbage`
- **Contract:** `clean` never removes a project's state or disks, configuration
  files, the current image of a project whose state remains, or an image a box
  uses, and `clean --dry-run` removes nothing. `rm` removes only the project it
  names (never `PINFOLD_PROJECT`'s), only once confirmed, never a live one, and
  keeps its configuration.
- **Scenario:**
  - Setup: a kept project with a live box and no clients (its image a retired
    profile's), beside an idle project with a project image and its agent image,
    a second retired profile's image, an artifact version no pin names, and
    another builder root's build cache beside a directory pinfold did not make.
  - `clean --dry-run` keeps that unpinned version.
  - `rm --yes` with only `PINFOLD_PROJECT` set, and `rm` of the idle project
    with neither a terminal nor `--yes`, are refused (`project-required`,
    `confirmation-required`) and keep its state and disks.
  - `clean` keeps both projects' state and disks, the idle project's runnable
    agent image, the live box's image, and the directory pinfold did not make;
    `box up` finds both images.
  - `rm --yes` of the live project is refused `project-in-use`. After `rm --yes`
    of the idle one, the live project's state and disks stay, and a write still
    reads back through its box. The idle project's configuration file is
    unchanged.
  - A rebuild that moves the name off the live box's image keeps that image.
- **Positive control:**
  - `clean` removes the second retired profile's image (`box up` refuses
    `image-missing`), the unpinned version, and the other builder root's cache.
  - `rm --yes` of the idle project removes its state, disks, and images.
  - Once the live box stops, `clean` removes the image the rebuild superseded.

<a id="g26"></a>
### G26 — Credentials stay on the host

- **Test:** `crates/e2e/tests/e2e/credentials.rs::credentials_stay_on_the_host`
- **Contract:** pinfold adds a route's credential at the proxy, on every request
  to a routed host, followed URLs included, and never puts it in the box; an
  upstream that returns it can still hand it back
  ([spec/threat-model.md](spec/threat-model.md)). Optional `methods` and `paths`
  restrict a route on segment boundaries, strip method-override headers, and
  refuse raw or single-encoded traversal. A `from` variable's, 1Password
  reference's, or `PINFOLD_ENV_` value reaches the box's environment, never host
  argv, the runtime's records, or a file pinfold writes.
- **Scenario:**
  - One box with a scoped injecting route (`methods = ["GET"]`,
    `paths = ["/v1"]`), a scoped Claude login route (`methods = ["POST"]`,
    `paths = ["/v1"]`), and GitHub and Pi (`openrouter`, `google`) login routes
    at host fixtures, plus a `from` variable, a 1Password reference (stand-in
    `op`), and a `PINFOLD_ENV_` value.
  - A launch whose reference the stand-in `op` refuses exits `125` with none of
    `op`'s output.
  - Out-of-scope requests to the injecting route (wrong method, `/v10/ok`
    segment-boundary mismatch, `/v1/../secret`, `/v1/..;/secret`,
    `/v1/%2e%2e/secret`, `/v1/%2fsecret`) and over TLS to the Claude login route
    (wrong method, `/v2/messages`) each get `403` logged `route scope` with no
    upstream request.
  - `X-HTTP-Method-Override` and `X-Original-URL` are stripped on the scoped
    injecting route.
  - The guest sends its own credential fields, in other letter cases and under a
    `Connection` nomination, through each route, including the generated rewrite
    of a `git@github.com:` remote and a followed `upload_url`: each fixture
    receives only the host's credential.
  - A credential query (`Access_token`) gets `403` `login credential query` with
    no upstream request.
  - No route credential (plain, hex, or as the GitHub Basic value) appears in
    the box's environment, any file it can read, its home disk, or the egress
    log.
  - On the host, no secret (plain, hex, or as that Basic value) appears in any
    file under the state, config, or cache roots or in any process argv; the one
    exemption is the `from`, reference, and `PINFOLD_ENV_` values on the home
    disk and the box's `/tmp` scratch image, which box work writes. A
    configuration literal appears in its own file and no other.
- **Positive control:**
  - The same requests without the credential query (including `?alt=sse` on
    Google) and `GET /v1`, `GET /v1/ok`, and `GET /v1/ok?x=/../` on the
    injecting route succeed.
  - The `from`, reference, and `PINFOLD_ENV_` values arrive in the box's
    environment.
  - The box search and host sweep each find the box's canary on the home disk,
    and `ps` finds one in the session's argv.
  - The session differing only in the refused reference starts.
  - Claude and Pi (`openrouter`, `google`) each complete a fixture exchange
    through their generated configuration.

<a id="g38"></a>
### G38 — Every egress decision is recorded, or the box stops

- **Test:** `crates/e2e/tests/e2e/records.rs::every_egress_decision_is_recorded_or_the_box_stops`
- **Contract:** Each run has its own egress log and launch record. The launch
  record is the policy applied at start.
- **Scenario:**
  - The live egress log is padded to one byte below its 128 MiB cap.
  - The next route request stops the owner with `audit-log` and exit `1`, and
    the log's length is unchanged.
- **Positive control:**
  - In a second run of the same name under another allowlist and memory, an
    allowed and a refused request each appear once in that run's log, and the
    first run's log and launch record are unchanged.
  - Each run's launch record names the allowlist, routes, `cpus`, and `memory`
    it applied, and env names without values.

<a id="g44"></a>
### G44 — Image work stays in its own VM

- **Test:** `crates/e2e/tests/e2e/build.rs::image_work_stays_in_its_own_vm`
- **Contract:** A build's `RUN` steps have no network but the build's proxy,
  which refuses the egress proxy's refused addresses
  ([spec/proxy.md#dns-and-ip-refusals](spec/proxy.md#dns-and-ip-refusals)).
- **Scenario:**
  - In one build, a `RUN` step's direct connection to a public address,
    bypassing the proxy, fails.
  - Through the proxy, `localhost` gets `403` whose `Proxy-Status` `details`,
    seen by the `RUN` step, is `loopback`.
- **Positive control:**
  - In the same `RUN` step, `example.com` answers through the proxy, and the
    host reaches the address the direct connection tried.

<a id="g45"></a>
### G45 — Disk export and `cp` write safely without following box-planted links

- **Test:** `crates/e2e/tests/e2e/disk.rs::disk_export_writes_only_a_new_destination`
- **Contract:** Export copies a stopped disk's files into a new directory, never
  over an existing one, and `cp` copies from a running box without overwriting
  existing destinations unless `--force` is given or following a symlink at the
  destination. A forced copy that fails leaves the old destination or the
  complete new copy there.
- **Scenario:**
  - A stopped disk holding a symlink to a host path and an executable file is
    exported: the link is copied as a link, its target is untouched, and the
    file stays executable.
  - Export to an existing destination (a dangling symlink) is refused
    `destination-exists` and leaves the link unchanged.
  - Against a running box holding a file, `box cp` to a host symlink pointing at
    an outside host directory is refused `destination-exists` and writes nothing
    into that directory.
  - `box cp --force` to that symlink replaces the symlink itself with the file
    and leaves the target directory untouched.
  - `box cp --force` of a directory over a guest directory that holds a share is
    refused `spec`, and the share's file is still on the host.
- **Positive control:**
  - Export into a new destination succeeds.
  - `box cp` into a real host directory writes the file inside it.
  - `box cp --force` of the same directory over one without a mount replaces it.

<a id="g47"></a>
### G47 — A project's sessions share one box

- **Test:** `crates/e2e/tests/e2e/sessions.rs::a_projects_sessions_share_one_box`
- **Contract:** All of a project's sessions use one box under its startup
  configuration. One session ending does not end another, and a client with
  different configuration is refused. Only the launch that starts the box runs
  `op`. Everything a command wrote before it exited reaches a caller that keeps
  reading.
- **Scenario:**
  - Two simultaneous first launches, each with a stand-in `op` first on `PATH`
    returning the reference's value, share one owner and generation; the
    stand-in is called once, and the box has its value.
  - Killing one client ends its command group while the other keeps working.
  - A client whose `from` variable holds another value is refused
    `config-changed` naming `env.values`.
  - A client whose 1Password reference differs is refused `config-changed`
    naming `env.names`.
  - Every later client of the project (the same-value join, the three refused
    ones, and the exit-code runs) has a stand-in `op` that refuses every read
    first on `PATH`, and none calls it.
  - After the configuration file's allowlist changes mid-run, a new client is
    refused `config-changed` naming `allow`, and the started allowlist still
    decides for the running session.
  - Commands receive literal argv, including empty arguments and `--help`; exits
    `0`, `23`, `126`, and `127` pass through, and so does the `0` of a command
    that closed its terminal before it exited.
  - A client that reads a finished command's output only after the `1 s` limit
    on background output has passed gets every line.
- **Positive control:**
  - A client with the same `from` value joins the existing box and sees the
    reference's value.
  - A command that leaves a child holding its output still returns.

<a id="g48"></a>
### G48 — Share confinement, read-only folders, and protected paths

- **Test:** `crates/e2e/tests/e2e/share.rs::a_share_reaches_only_its_folder_and_a_protected_path_is_refused`
- **Contract:** Through a share the box reaches no host path outside its
  declared directory; a hard link inside the share to an outside file is not
  covered ([spec/threat-model.md](spec/threat-model.md)). A project's read-only
  folder is readable in the box and not writable through it. No mount or disk
  lies below a mount's destination. A folder overlapping a protected path is
  refused.
- **Scenario:**
  - A project whose read-only folder is a real directory inside the state root
    (or whose share folder contains the project's configuration directory,
    selected profile directory, or supplied init directory) is refused
    `host-path-in-project` by `-- CMD` at box start, with the state tree
    unchanged.
  - With that folder replaced by a host fixture folder at a fresh guest path,
    the box reads the fixture's unique file there; a write of bytes to it fails
    `EROFS` and the host file is unchanged.
  - In a running box with a share mount, the box follows an outward symlink and
    cannot read an unmounted host fixture.
  - A `box up` whose read-only mount's destination lies below another read-only
    mount's is refused `spec`.
- **Positive control:**
  - With the valid fixture folder and sibling share, the project runs.
  - The same `box up` with the two read-only mounts side by side starts.
