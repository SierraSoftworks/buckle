// The rollout page: the pipeline draws every target once, with a card for
// each; what changes is listed area by area beside the one that is open; and
// approving a phase goes through a confirmation that names what it binds.

import { describe, test } from "node:test";
import { act, assert, card, decide, decisions, eventually, heading, offered, open, openTarget } from "./helpers.mjs";

const STATES = [
  "pending", "plan-pending", "planned", "held", "applying",
  "baking", "healthy", "failed", "rolled-back", "skipped",
];

describe("the rollout pipeline", () => {
  test("shows one block per unit, each in exactly one stage", async () => {
    const { page, close } = await open("/rollouts/42");
    assert.equal(await heading(page), "Rollout #42");
    const blocks = page.locator(".pipeline .stage .block");
    await blocks.first().waitFor();
    const units = await blocks.evaluateAll((els) => els.map((e) => [e.dataset.host, e.dataset.workload ?? ""].join("/")));
    assert.equal(units.length, 33, "the rollout targets 25 hosts, 6 workloads and 2 stacks");
    assert.equal(new Set(units).size, units.length, "no unit is drawn twice");
    // Stage membership: each host appears under one data-stage only.
    const byStage = await page.locator(".stage").evaluateAll((stages) =>
      stages.map((s) => [s.dataset.stage, [...s.querySelectorAll(".block")].map((b) => b.dataset.host)]),
    );
    assert.deepEqual(byStage.map(([s]) => s), ["canary", "home", "cloud", "everything-else", "stragglers"]);
    assert.deepEqual(byStage[0][1], ["pi-1"]);
    assert.ok(byStage[4][1].includes("edge-1"));
    // Every rollout state is on the page.
    const states = new Set(await blocks.evaluateAll((els) => els.map((e) => e.dataset.state)));
    for (const s of STATES) assert.ok(states.has(s), `a ${s} block`);
    // A large stage wraps onto rows.
    const cloud = page.locator('.stage[data-stage="cloud"] .stage__blocks').first();
    assert.equal(await cloud.evaluate((el) => getComputedStyle(el).getPropertyValue("--per-row").trim()), "5");
    await close();
  });

  test("a block's card says where its target stands and why, on hover and focus", async () => {
    const { page, close } = await open("/rollouts/42");
    const block = page.locator('.block[data-host="pi-5"]');
    assert.match(await block.getAttribute("aria-label"), /^pi-5: failed: nomad failed on pi-5.*needs attention/);
    await block.hover();
    const pi5 = card(page, "pi-5");
    await pi5.waitFor();
    const said = await pi5.textContent();
    for (const want of [/failed/, /nomad failed on pi-5, and rolling it back failed too/, /To fix: /, /nomad\/api failing/]) assert.match(said, want);
    // How far it is through what it changes: the step that failed.
    assert.match(await pi5.locator('[data-module="nomad"]').textContent(), /step 2 of \d+: nomad\.hcl/);
    // It holds the target's own actions, so the pointer can go into it.
    await pi5.getByRole("link", { name: "Open host" }).hover();
    assert.equal((await offered(pi5.getByTestId("host-actions"))).face, "Retry…");
    await page.keyboard.press("Escape");
    await pi5.waitFor({ state: "detached" });
    // The keyboard gets the same.
    await page.locator('.block[data-host="pi-3"]').focus();
    await card(page, "pi-3").getByText(/left/).waitFor();
    await close();
  });

  test("a block opens its target below, and again closes it", async () => {
    const { page, close } = await open("/rollouts/42");
    const block = page.locator('.block[data-host="pi-5"]');
    const target = await openTarget(page, "pi-5");
    assert.equal(await block.getAttribute("aria-pressed"), "true");
    assert.match(page.url(), /target=pi-5/);
    assert.match(await target.getByTestId("target-checks").textContent(), /failing.*nomad\/api/s);
    await target.getByRole("link", { name: "Open host" }).waitFor();
    await block.click();
    await target.waitFor({ state: "detached" });
    await page.getByTestId("area-name").waitFor();
    await close();
  });

  test("on a phone, a block brings what it opens into view", async () => {
    const { page, close } = await open("/rollouts/42", { viewport: { width: 390, height: 844 } });
    const target = await openTarget(page, "pi-1");
    await eventually(async () => assert.ok((await target.boundingBox()).y < 600));
    await close();
  });

  test("the gate in front of an unapproved stage waits, then closes once the stages before it are done", async () => {
    for (const [flags, wants] of [["", [/gate--waiting/]], ["awaiting", [/gate--awaiting/, /gate--closed/]]]) {
      const { page, close } = await open("/rollouts/42", { flags });
      const cloud = page.locator('.pipeline__step:has(.stage[data-stage="cloud"])');
      await cloud.locator(".gate").waitFor();
      for (const want of wants) assert.match(await cloud.locator(".gate").getAttribute("class"), want);
      // Only what can be approved now asks for someone.
      const asks = await cloud.locator(".block.state--needs-you").count();
      assert.equal(asks > 0, flags === "awaiting", `${asks} blocks ask for approval`);
      await close();
    }
  });

  test("workloads follow the hosts in a section per cluster, waiting ones hollow and unchanged ones by their state", async () => {
    const { page, close } = await open("/rollouts/42");
    const home = page.locator('.stage[data-stage="home"]');
    const section = home.locator('.stage__cluster[data-cluster="home-nomad"]');
    await section.waitFor();
    assert.equal((await section.locator(".stage__cluster-label").textContent()).trim(), "home-nomad");
    // Hosts come first, then the cluster's workloads.
    const order = await home.locator(".block").evaluateAll((els) => els.map((e) => e.dataset.workload ?? "host"));
    assert.equal(order.indexOf("atuin"), order.length - 4, "workloads after every host");
    // postgresql and paste change nothing, nor does the stack beside them:
    // drawn by their state, and counted.
    for (const w of ["postgresql", "paste"]) {
      assert.match(await section.locator(`.block[data-workload="${w}"]`).getAttribute("class"), /state--ok/);
    }
    assert.match(await home.locator(".stage__meta").first().textContent(), /3 unchanged/);
    // A workload that left the configuration is struck through.
    assert.match(await section.locator('.block[data-workload="grey"]').getAttribute("class"), /block--removal/);
    assert.match(await page.locator('.block[data-workload="grafana"]').getAttribute("class"), /state--waiting/);
    // Their cards: what applies one, where it waits (in the server's words),
    // and the way to the workload at its cluster.
    const says = async (name, want) => {
      await page.locator(`.block[data-workload="${name}"]`).hover();
      const shown = card(page, name);
      await shown.waitFor();
      await eventually(async () => assert.match(await shown.textContent(), want));
      return shown;
    };
    const atuin = await says("atuin", /on home-nomad.*Applied by pi-1.*server 1\/2 healthy/s);
    assert.match(await atuin.getByRole("link", { name: "Open workload" }).getAttribute("href"), /^\/workloads\/atuin\?cluster=home-nomad/);
    await says("grey", /Left the configuration: this removes it/);
    await says("grafana", /needs host\/nomad: waiting for lab-1, lab-3/);
    await close();
  });
});

describe("what a rollout changes", () => {
  const area = (page, name) => page.locator(`.area[data-area="${name}"]`);

  test("lists its areas with how far each is, the one in trouble open", async () => {
    const { page, close } = await open("/rollouts/42");
    await area(page, "nomad").waitFor();
    for (const [name, want] of [
      ["common", /\d+\/21.*Applied on \d+ of 21/s],
      ["nomad", /\/20.*Stopped by pi-5/s],
      ["atuin", /0\/1.*server 1\/2 healthy/s],
      ["grey", /Needs approval in cloud/],
      ["otel_ebpf_profiler", /Held on nas-1/],
      ["grafana", /Not planned yet/],
    ]) {
      await eventually(async () => assert.match(await area(page, name).textContent(), want));
    }
    assert.equal(await area(page, "tailscale").count(), 0, "a module that changes nothing is no area");
    assert.match(await page.getByTestId("areas-foot").textContent(), /tailscale.*not changed by this commit.*No plan yet: .*az-1/s);
    assert.equal(await page.getByTestId("area-name").textContent(), "nomad");
    // Nothing was picked, so nothing in the pipeline is set back.
    assert.equal(await page.locator(".block--dim").count(), 0);
    await close();
  });

  test("an area says what went wrong and what it changes, a diff at a time", async () => {
    const { page, close } = await open("/rollouts/42");
    const pane = page.getByTestId("area-pane");
    const failed = pane.getByTestId("area-problem").filter({ hasText: "pi-5 failed" });
    await eventually(async () => assert.match(await failed.textContent(), /rejected by its validator.*No other target starts nomad.*To fix:/s));
    await pane.getByTestId("area-problem").filter({ hasText: "nas-1 is held" }).waitFor();
    const change = (resource) => pane.locator(`.change[data-resource="${resource}"]`);
    assert.match(await change("apt.package[nomad]").textContent(), /1\.9\.2 → 1\.9\.3/);
    // The change that failed is open, its secrets only as tokens.
    const template = await change("file.template[/etc/nomad.d/nomad.hcl]").textContent();
    assert.match(template, /«secret:nomad_server@3f9a»/);
    // The rest open on demand, host values as placeholders.
    const client = change("file.template[/etc/nomad.d/client.hcl]");
    assert.equal(await client.locator(".diff").count(), 0);
    await client.getByRole("button", { name: /^Diff of/ }).click();
    const fact = client.locator('.fact[data-fact="target.id"]').first();
    await fact.hover();
    const tip = page.getByRole("tooltip");
    await tip.waitFor();
    assert.match(await tip.textContent(), /target\.id.*pi-1/s);
    // What it waits on, and how much of its limit is in use.
    assert.match(await pane.getByTestId("area-foot").textContent(), /Runs after tailscale, docker/);
    assert.match(await pane.getByTestId("area-limit").textContent(), /in flight.*held by a failure/);
    await failed.getByRole("button", { name: "Retry pi-5" }).click();
    await page.getByRole("status").filter({ hasText: "pi-5: retry sent." }).waitFor();
    await eventually(async () => assert.equal(await failed.count(), 0));
    await close();
  });

  test("picking an area points out its targets in the pipeline, and is kept in the URL", async () => {
    const { page, close } = await open("/rollouts/42");
    await area(page, "grey").click();
    await eventually(async () => assert.match(page.url(), /area=grey/));
    const lit = page.locator(".block:not(.block--dim)");
    assert.equal(await lit.count(), 5, "four hosts and the workload");
    const pane = page.getByTestId("area-pane");
    // What its plan warns of is told with it, a long one wrapped.
    const warnings = pane.getByTestId("plan-warning");
    assert.equal(await warnings.count(), 2);
    const [box, around] = [await warnings.last().boundingBox(), await pane.boundingBox()];
    assert.ok(box.x + box.width <= around.x + around.width + 1);
    assert.match(await pane.locator(".change .change__scope").first().textContent(), /cloud/);
    await area(page, "grey").click();
    await eventually(async () => assert.equal(await page.locator(".block--dim").count(), 0));
    await close();
    const again = await open("/rollouts/42", { flags: "area=grey" });
    await again.page.locator('.area--open[data-area="grey"]').waitFor();
    await again.close();
  });

  test("an area's progress has a bar and the health of each target, and its resources once open", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "area=nomad" });
    await page.getByTestId("area-view").getByRole("radio", { name: "Progress" }).click();
    const list = page.getByTestId("area-progress");
    const row = (target) => list.locator(`[data-target="${target}"]`);
    await eventually(async () => assert.match(await row("pi-5").textContent(), /failed.*so did its rollback/));
    assert.match(await row("pi-5").getByRole("img").getAttribute("aria-label"), /1 done.*1 failed/);
    assert.equal(await list.locator("[data-target]").first().getAttribute("data-target"), "pi-5", "what failed comes first");
    assert.match(await row("pi-3").textContent(), /baking.*left/);
    // Its resources are in the page only while it is open.
    const items = row("pi-5").locator("[data-resource]");
    assert.equal(await items.count(), 0);
    const toggle = row("pi-5").getByRole("button", { name: "Resources of pi-5" });
    await toggle.click();
    const states = await items.evaluateAll((els) => els.map((e) => e.dataset.state));
    assert.deepEqual(states.slice(0, 2), ["done", "failed"]);
    assert.match(await items.nth(1).textContent(), /nomad\.hcl/);
    await toggle.click();
    await eventually(async () => assert.equal(await items.count(), 0));
    await row("pi-5").getByRole("button", { name: "pi-5", exact: true }).click();
    const target = page.locator('[data-testid="rollout-target"][data-target="pi-5"]');
    await target.waitFor();
    await page.getByRole("button", { name: "Back to nomad" }).click();
    await list.waitFor();
    await close();
  });
});

describe("approving a phase", () => {
  test("is offered beside the rollout's other actions, once the phases before it finish", async () => {
    const { page, close } = await open("/rollouts/42");
    // home is still running, so cloud can be reviewed but not approved.
    const approve = page.locator(".page-head").getByRole("button", { name: "Approve cloud…" });
    await approve.waitFor();
    assert.ok(await approve.isDisabled(), "cloud waits for home");
    assert.match(await page.getByTestId("approve-phase").getAttribute("title"), /home/);
    assert.match(await page.getByTestId("approval-wanted").textContent(), /cloud needs approval once home is done/);
    await close();
    const viewer = await open("/rollouts/42", { flags: "awaiting&role=viewer" });
    await viewer.page.getByTestId("approval-wanted").waitFor();
    assert.equal(await viewer.page.getByTestId("approve-phase").count(), 0);
    await viewer.close();
  });

  test("names what it binds, and what the plan warns of", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "awaiting" });
    await page.getByRole("button", { name: "Approve cloud…" }).click();
    const dialog = page.getByRole("alertdialog", { name: "Approve cloud of rollout #42" });
    await dialog.waitFor();
    const summary = await dialog.getByTestId("approval-summary").textContent();
    assert.match(summary, /12 hosts and 1 stack/);
    assert.match(summary, /6 destructive steps, including 3 removals/);
    assert.match(summary, /5b1c9e02 e07aa341/);
    assert.match(await dialog.getByTestId("approval-warnings").textContent(), /apt\.package\[grey-agent\]/);
    const approve = dialog.getByRole("button", { name: "Approve 12 hosts and 1 stack" });
    assert.ok(await approve.isDisabled(), "approval waits for the destructive steps to be acknowledged");
    await dialog.getByRole("checkbox", { name: /I have reviewed the 6 destructive steps/ }).check();
    assert.ok(await approve.isEnabled());
    await dialog.getByRole("textbox", { name: /Note/ }).fill("grey is retired; reviewed with bob");
    await approve.click();

    await page.getByRole("status").filter({ hasText: "Approved cloud: 3 plans bound." }).waitFor();
    await dialog.waitFor({ state: "detached" });
    await eventually(async () => {
      const gate = page.locator('.pipeline__step:has(.stage[data-stage="cloud"]) .gate');
      assert.doesNotMatch(await gate.getAttribute("class"), /gate--closed/);
    });
    assert.equal(await page.locator('.stage[data-stage="cloud"] .state--needs-you').count(), 0);
    await close();
  });

  test("dialogs keep the keyboard and close on Escape", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "awaiting" });
    await page.getByRole("button", { name: "Approve cloud…" }).click();
    const dialog = page.getByRole("alertdialog");
    await dialog.waitFor();
    // Focus starts inside the dialog and Tab cannot leave it.
    for (let i = 0; i < 8; i++) {
      await page.keyboard.press("Tab");
      // A native modal dialog: Tab passes the browser's own controls (the
      // body is focused) between its last and first control, never the page.
      const inside = await dialog.evaluate((d) => d.contains(document.activeElement) || document.activeElement === document.body);
      assert.ok(inside, `tab ${i} stayed inside`);
    }
    await page.keyboard.press("Escape");
    await dialog.waitFor({ state: "detached" });
    await close();
  });

  test("aborting asks for the rollout to be named", async () => {
    const { page, close } = await open("/rollouts/42");
    await decide(page, "Abort…");
    const dialog = page.getByRole("alertdialog", { name: "Abort rollout #42" });
    const confirm = dialog.getByRole("button", { name: "Abort rollout" });
    assert.ok(await confirm.isDisabled());
    await dialog.getByRole("textbox", { name: /Type/ }).fill("#42");
    await confirm.click();
    await page.locator('.page-head .standing[data-standing="off"]', { hasText: /aborted/i }).waitFor();
    assert.equal(await page.getByTestId("rollout-controls").count(), 0, "a finished rollout has no actions");
    await close();
  });

  test("clicking the name to type copies it, but it still has to be pasted", async () => {
    const { page, context, close } = await open("/rollouts/42");
    await context.grantPermissions(["clipboard-read", "clipboard-write"]);
    await decide(page, "Abort…");
    const dialog = page.getByRole("alertdialog", { name: "Abort rollout #42" });
    const confirm = dialog.getByRole("button", { name: "Abort rollout" });
    const box = dialog.getByRole("textbox", { name: /Type/ });
    await dialog.locator(".yi-confirm__word").click();
    assert.equal(await page.evaluate(() => navigator.clipboard.readText()), "#42");
    assert.ok(await box.evaluate((el) => el === document.activeElement), "focus moves to the box");
    assert.ok(await confirm.isDisabled(), "copying alone does not confirm");
    await page.keyboard.press("ControlOrMeta+V");
    assert.equal(await box.inputValue(), "#42");
    assert.ok(await confirm.isEnabled());
    await page.keyboard.press("Escape");
    await close();
  });

  test("rejecting a rollout held at a gate needs a reason and ends it", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "awaiting" });
    await page.locator(".page-head .standing", { hasText: "waits for approval" }).waitFor();
    await decide(page, "Reject…");
    const dialog = page.getByRole("alertdialog", { name: "Reject rollout #42" });
    const confirm = dialog.getByRole("button", { name: "Reject rollout" });
    await dialog.getByRole("textbox", { name: /Type/ }).fill("#42");
    assert.ok(await confirm.isDisabled(), "a reason is required");
    await dialog.getByRole("textbox", { name: /Reason/ }).fill("grey's removal takes the agent token too early");
    await confirm.click();
    await page.locator('.page-head .standing[data-standing="off"]', { hasText: /aborted/i }).waitFor();
    await page.locator(".timeline__kind", { hasText: "rollout.reject" }).first().waitFor();
    await close();
  });

  test("a running rollout offers no reject, only abort", async () => {
    const { page, close } = await open("/rollouts/42");
    await page.getByTestId("rollout-controls").waitFor();
    const { face, menu } = await decisions(page);
    assert.equal(face, "Pause", "no approval while an earlier phase runs");
    assert.ok(!menu.some((m) => m.startsWith("Approve")));
    assert.ok(!menu.includes("Reject…"));
    for (const want of ["Retry", "Expedite…", "Roll back…", "Abort…"]) assert.ok(menu.includes(want), want);
    await close();
  });

  test("a host whose apply failed is retried from its error", async () => {
    const { page, close } = await open("/rollouts/42");
    const target = await openTarget(page, "pi-5");
    // pi-5 failed applying a plan it had, so re-planning it applies again.
    await target.getByTestId("host-replan").getByRole("button", { name: "Retry", exact: true }).click();
    await page.getByRole("status").filter({ hasText: "pi-5: retry sent." }).waitFor();
    assert.equal(await page.getByTestId("host-replan").count(), 0, "a re-planned host has no error to act on");
    await close();
  });

  test("a host already done is redeployed from its block's card", async () => {
    const { page, close } = await open("/rollouts/42");
    const block = page.locator('.block[data-host="pi-1"]');
    await block.hover();
    await act(card(page, "pi-1").getByTestId("host-actions"), "Redeploy…");
    await page.getByRole("alertdialog", { name: "Redeploy pi-1" }).getByRole("button", { name: "Redeploy pi-1" }).click();
    await page.getByRole("status").filter({ hasText: "pi-1: redeploy sent." }).waitFor();
    await eventually(async () => assert.equal(await block.getAttribute("data-state"), "applying"));
    await close();
  });

  test("a baking host is expedited from its menu", async () => {
    const { page, close } = await open("/rollouts/42");
    const target = await openTarget(page, "pi-3");
    await act(target.getByTestId("host-actions"), "Expedite…");
    await page.getByRole("alertdialog", { name: "Expedite pi-3" }).getByRole("button", { name: "Expedite pi-3" }).click();
    await page.getByRole("status").filter({ hasText: "pi-3: expedite sent." }).waitFor();
    await eventually(async () => assert.equal(await page.locator('.block[data-host="pi-3"]').getAttribute("data-state"), "healthy"));
    await close();
  });

  test("retrying a paused rollout re-plans its failed hosts", async () => {
    const { page, close } = await open("/rollouts/42");
    await decide(page, "Pause");
    await page.getByRole("alertdialog", { name: "Pause rollout #42" }).getByRole("button", { name: "Pause rollout" }).click();
    await decide(page, "Retry");
    const dialog = page.getByRole("alertdialog", { name: "Retry rollout #42" });
    assert.match(await dialog.textContent(), /pi-5/);
    await dialog.getByRole("button", { name: "Retry" }).click();
    await page.locator(".page-head .standing", { hasText: "Rolling out" }).waitFor();
    await close();
  });

  test("a failed host can continue with its failing checks waived", async () => {
    const { page, close } = await open("/rollouts/42");
    const target = await openTarget(page, "pi-5");
    await act(target.getByTestId("host-actions"), "Continue with checks waived…");
    const dialog = page.getByRole("alertdialog", { name: "Continue pi-5 with checks waived" });
    await dialog.getByRole("checkbox").check();
    await dialog.getByRole("button", { name: "Waive 1 check and continue" }).click();
    await page.getByRole("status").filter({ hasText: "pi-5: continuing with nomad/api waived." }).waitFor();
    await eventually(async () => assert.equal(await page.locator('.block[data-host="pi-5"]').getAttribute("data-state"), "applying"));
    await close();
  });
});

describe("live updates", () => {
  test("the pipeline moves as events arrive", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "live" });
    const block = page.locator('.block[data-host="pi-4"]');
    await block.waitFor();
    assert.equal(await block.getAttribute("data-state"), "applying");
    await eventually(async () => assert.equal(await block.getAttribute("data-state"), "baking"), 15_000);
    await close();
  });

  test("a host's ticker gains a marker and a segment as it moves on", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "live" });
    await openTarget(page, "pi-4");
    const ticker = page.getByTestId("host-ticker");
    await ticker.waitFor();
    const before = await ticker.locator(".ticker__marker").count();
    await ticker.locator('.ticker__marker[data-kind="rollout.host.baking"]').waitFor({ timeout: 15_000 });
    assert.equal(await ticker.locator(".ticker__marker").count(), before + 1, "appended once");
    await ticker.locator('.ticker__seg[data-state="baking"]').waitFor();
    await close();
  });
});

describe("a target's part in the rollout", () => {
  test("its ticker has the event behind each marker", async () => {
    const { page, close } = await open("/rollouts/42");
    const target = await openTarget(page, "pi-1");
    const ticker = target.getByTestId("host-ticker");
    await ticker.waitFor();
    // What a host went through, from the rollout's start; no checks in question.
    assert.equal(await target.getByTestId("target-checks").count(), 0);
    assert.match(await ticker.locator(".ticker__axis").textContent(), /T\+/);
    const healthy = ticker.locator('.ticker__marker[data-kind="rollout.host.healthy"]');
    await healthy.hover();
    const pop = healthy.locator(".ticker__pop");
    await pop.waitFor({ state: "visible" });
    assert.match(await pop.textContent(), /Bake window passed/);
    await close();
  });

  test("shows its plan until it has a run, and says when that changed", async () => {
    const { page, close } = await open("/rollouts/42");
    const target = await openTarget(page, "hz-3");
    assert.match(await target.textContent(), /Its plan changed since the rollout started/);
    const plan = target.getByTestId("rollout-host-run");
    assert.match(await plan.getByTestId("tally").first().textContent(), /^\+\d+~\d+-\d+/);
    assert.ok((await plan.locator("details").count()) > 0);
    await close();
  });
});
