// Every page renders in demo mode, with its loading, empty and error states
// and its admin controls only for admins.

import { describe, test } from "node:test";
import { act, assert, decide, decisions, eventually, heading, offered, open } from "./helpers.mjs";

describe("every page renders in demo mode", () => {
  test("overview shows its targets and units in a bar each and the latest rollout's card", async () => {
    const { page, close } = await open("/");
    assert.equal(await heading(page), "Overview");
    // Every target and every unit by its state now, each in a bar of its own
    // that leads to the list it counts.
    const bar = page.getByTestId("fleet-bar");
    const counted = (of) => bar.locator(`[data-of="${of}"]`);
    await counted("units").waitFor();
    for (const [of, path] of [["targets", "/targets"], ["units", "/units"]]) {
      assert.match(await counted(of).textContent(), /\d+ ok.*\d+ failed/s);
      assert.ok((await counted(of).getByRole("link", { name: new RegExp(`\\d+ ${of}`) }).getAttribute("href")).endsWith(path));
    }
    // The latest rollout: its name leads the subject, and the card carries
    // its state, what it changes and its progress. Its controls sit at the
    // top right of the card they act on.
    await page.locator(".overview__rollout .yi-panel__actions").getByTestId("rollout-controls").getByRole("button", { name: "Pause" }).waitFor();
    const card = page.locator(".overview__rollout .commit");
    assert.equal((await card.locator(".commit__rollout").textContent()).trim(), "#42");
    assert.match(await card.locator(".commit__meta").textContent(), /\d+ units/);
    const line = card.locator(".rollout-line");
    assert.match(await line.textContent(), /rolling.*in home.*\d+\/\d+ done/);
    assert.match(await line.getByTestId("tally").textContent(), /~\d+/);
    await page.locator('.overview__fleet .stage[data-stage="not in this rollout"] a.block').first().waitFor();
    const drawn = await page.locator(".overview__fleet a.block").count();
    // Units of clusters are drawn beside the hosts but are not counted with them.
    const workloads = await page.locator(".overview__fleet [data-cluster] a.block").count();
    // So are Terraform's, those the rollout leaves out beside the rest.
    const stacks = page.locator(".overview__fleet [data-testid='stage-stacks'] a.block");
    assert.equal(drawn - workloads - (await stacks.count()), 27, "every host in the fleet is on the map");
    for (const [stage, name] of [["cloud", "dns"], ["home", "backups"], ["not in this rollout", "grey-site"]]) {
      await page.locator(`.overview__fleet .stage[data-stage="${stage}"] .block[data-host="stack:${name}"]`).waitFor();
    }
    assert.ok(workloads >= 1, "a cluster's units are on the map");
    assert.equal(await page.locator(".gitlog__item").count(), 5);
    await close();
  });

  test("the bell lists what needs attention", async () => {
    const { page, close } = await open("/rollouts");
    const bell = page.getByTestId("attention-bell");
    const button = bell.getByRole("button", { name: /items? needs? attention/ });
    assert.match(await bell.textContent(), /\d+/);
    assert.equal(await bell.locator(".yi-notification-list").count(), 0, "the list is only in the page while open");
    await button.click();
    const list = bell.locator(".yi-notification-list");
    assert.match(await list.textContent(), /awaiting registration approval/);
    assert.match(await list.textContent(), /expected 2\.0\.0-dev\.5/);
    assert.match(await list.textContent(), /failed in home/);
    // Each failing check by name, and the server-side additions.
    assert.match(await list.textContent(), /nomad\/api failing/);
    assert.match(await list.textContent(), /skipped the run due/);
    await page.keyboard.press("Escape");
    await eventually(async () => assert.equal(await list.count(), 0));
    await close();
  });

  test("the overview approves and pauses the latest rollout in place", async () => {
    const { page, close } = await open("/", { flags: "awaiting" });
    const controls = page.getByTestId("rollout-controls");
    await controls.getByRole("button", { name: "Approve cloud…" }).click();
    const dialog = page.getByRole("alertdialog", { name: "Approve cloud of rollout #42" });
    assert.match(await dialog.getByTestId("approval-summary").textContent(), /12 hosts/);
    await dialog.getByRole("checkbox", { name: /I have reviewed/ }).check();
    await dialog.getByRole("button", { name: "Approve 12 hosts and 1 unit" }).click();
    await page.getByRole("status").filter({ hasText: "Approved cloud: 3 plans bound." }).waitFor();
    await decide(page, "Pause");
    await page.getByRole("alertdialog", { name: "Pause rollout #42" }).getByRole("button", { name: "Pause rollout" }).click();
    // Paused with a failed host: retrying it is the face, resuming past
    // it is skipping the phase.
    await eventually(async () => {
      const { face, menu } = await decisions(page);
      assert.equal(face, "Retry");
      assert.ok(menu.includes("Skip this phase…"));
    });
    await close();
  });

  test("a viewer sees the latest rollout without its controls", async () => {
    const { page, close } = await open("/", { flags: "role=viewer" });
    await page.locator(".overview__fleet a.block").first().waitFor();
    assert.equal(await page.getByTestId("rollout-controls").count(), 0);
    await close();
  });

  test("rollouts are the commit history, each with its rollout's progress and controls", async () => {
    const { page, close } = await open("/rollouts");
    assert.equal(await heading(page), "Rollouts");
    // Commits; operators' actions stand between them (tested below).
    const items = page.locator(".gitlog__item:not(.gitlog__item--action)");
    await items.first().waitFor();
    assert.equal(await items.count(), 8);
    // A rollout line under each rolled-out commit: its state and progress.
    const text = await page.locator(".gitlog").textContent();
    for (const s of ["rolling", "completed", "rolled back", "aborted", "skipped"]) assert.ok(text.includes(s), s);
    assert.match(await items.first().locator(".rollout-line").textContent(), /\d+\/\d+ done/);
    // The same card as the Overview's: the rollout's name leads the subject.
    assert.equal((await items.first().locator(".commit__rollout").textContent()).trim(), "#42");
    // The message body is part of the card.
    assert.match(await items.first().textContent(), /allocation GC stall/);
    // One control per card: [Running] for the rollout in progress, [Stable] and
    // Repair for the release the fleet is on, an orange Rollback for every older one, and
    // [Corrupt] for a rejected commit, which cannot be deployed but can be
    // validated again (a newer server may accept it).
    assert.equal(await items.first().locator(".marker", { hasText: "Running" }).count(), 1);
    assert.equal(await page.locator(".marker", { hasText: "Stable" }).count(), 1);
    const stable = page.locator(".gitlog__item--stable");
    assert.equal(await stable.locator(".marker", { hasText: "Stable" }).count(), 1);
    assert.equal(await stable.getByRole("button", { name: "Repair…", exact: true }).count(), 1);
    assert.equal(await page.getByRole("button", { name: "Rollback…", exact: true }).count(), 5);
    const rejected = page.locator(".gitlog__item--rejected");
    assert.equal(await rejected.locator(".marker", { hasText: "Corrupt" }).count(), 1);
    const aside = rejected.locator(".commit__aside .yi-button:not(.yi-button--icon-only)");
    assert.equal(await aside.count(), 1);
    assert.equal((await aside.textContent()).trim(), "Re-validate");
    // A skipped rollout links to the newer one that superseded it.
    const skipped = items.filter({ hasText: "superseded by" });
    assert.match(await skipped.textContent(), /skipped/);
    await skipped.getByRole("link", { name: "#41" }).click();
    await page.waitForURL(/\/rollouts\/41$/);
    await page.goBack();
    await page.waitForURL(/\/rollouts(\?.*)?$/);
    // In-app navigation, no reload: the live store and demo mode survive.
    await items.first().locator(".commit__subject").click();
    assert.equal(await heading(page), "Rollout #42");
    assert.match(page.url(), /\/rollouts\/42$/);
    await close();
  });

  test("actions stand between the commits by when they ran, and the head's toggle narrows the timeline", async () => {
    const { page, close } = await open("/rollouts");
    const entries = page.locator(".gitlog__item");
    const actions = page.locator(".gitlog__item--action");
    await actions.first().waitFor();
    // Newest first by when each started: the action run of 2h ago stands
    // between rollout #42 (34m ago) and the commit of 3h ago.
    const kinds = await entries.evaluateAll((els) => els.map((e) => e.dataset.action ?? "commit"));
    const scheduled = ["upcoming", "skipped", "scheduled"];
    assert.deepEqual(kinds.filter((k) => !scheduled.includes(k)).slice(0, 3), ["commit", "run", "commit"]);
    assert.ok(kinds.includes("rollout"), "action rollouts are on the timeline");
    const run = actions.filter({ hasText: "Re-authenticate" });
    // Shaped like a commit: the action, then who ran it where and how it went.
    assert.equal((await run.locator(".commit__subject").textContent()).trim(), "Re-authenticate");
    assert.match(await run.locator(".commit__meta").textContent(), /Bob Builder.*on pi-1.*succeeded/);
    assert.equal((await run.locator(".action-entry__key").textContent()).trim(), "tailscale/reauth");
    // An action rollout as a commit's: name and action, who and how many
    // targets, then the rollout's progress.
    const rollout = actions.filter({ hasText: "Reload caddy" });
    assert.match(await rollout.locator(".commit__subject").textContent(), /^\S+\.\S+\.\S+\s*Reload caddy$/);
    assert.match(await rollout.locator(".commit__meta").textContent(), /Alice Operator.*3 targets/);
    assert.match(await rollout.locator(".rollout-line").textContent(), /completed.*3\/3 done/);
    const failed = actions.filter({ hasText: "did not come back" });
    assert.match(await failed.textContent(), /failed.*did not come back/);

    const toggle = page.getByTestId("rollouts-show");
    await toggle.getByRole("radio", { name: "Actions" }).click();
    await page.waitForURL(/[?&]show=actions/);
    await eventually(async () => assert.equal(await entries.count(), await actions.count()));
    assert.ok((await actions.count()) >= 3);
    await toggle.getByRole("radio", { name: "Repo" }).click();
    await page.waitForURL(/[?&]show=repo/);
    await eventually(async () => assert.equal(await actions.count(), 0));
    assert.equal(await entries.count(), 8);
    await toggle.getByRole("radio", { name: "All" }).click();
    await eventually(async () => assert.doesNotMatch(page.url(), /show=/));

    // An action rollout's line opens its rollout.
    await actions.filter({ hasText: "Reload caddy" }).locator(".commit__subject").click();
    assert.match(await heading(page), /^Rollout /);
    assert.match(await page.getByTestId("rollout-action").textContent(), /Reload caddy/);
    await close();
  });

  test("schedules' rollouts carry an alarm on the timeline, under each schedule's next run", async () => {
    const { page, close } = await open("/rollouts?show=actions");
    const entries = page.locator(".gitlog__item");
    await page.locator(".gitlog__item--scheduled").first().waitFor();
    const kinds = await entries.evaluateAll((els) => els.map((e) => e.dataset.action));
    // What the schedules run next stands above everything that happened.
    assert.deepEqual(kinds.slice(0, 2), ["upcoming", "upcoming"]);
    assert.ok(kinds.includes("skipped") && kinds.includes("scheduled"), kinds.join());
    const run = page.locator('.gitlog__item[data-action="scheduled"]').first();
    assert.match(await run.locator(".commit__meta").textContent(), /weekly-upgrades.*4 targets/);
    assert.match(await run.locator(".action-entry__icon").getAttribute("title"), /scheduled/);
    // The schedule's name opens the schedule.
    await run.locator(".action-entry__schedule").click();
    assert.equal(await heading(page), "weekly-upgrades");
    await close();
  });

  test("schedules list their next and latest runs, and a schedule its targets and runs", async () => {
    const { page, close } = await open("/schedules");
    assert.equal(await heading(page), "Schedules");
    const rows = page.getByTestId("schedules-table").locator("tbody tr");
    await rows.first().waitFor();
    assert.equal(await rows.count(), 2);
    const weekly = rows.filter({ hasText: "weekly-upgrades" });
    assert.match(await weekly.textContent(), /Upgrade packages and reboot.*At 04:00 on Sunday.*in \d+d.*completed/);
    assert.match(await rows.filter({ hasText: "nightly-grafana-restart" }).textContent(), /skipped.*under way/);

    await weekly.locator("td").nth(2).click();
    assert.equal(await heading(page), "weekly-upgrades");
    const targets = page.getByTestId("schedule-targets").locator("tbody tr");
    await targets.first().waitFor();
    assert.match(await targets.filter({ hasText: "pi-1" }).textContent(), /healthy/);
    assert.match(await targets.filter({ hasText: "nas" }).textContent(), /not in its latest run/);
    const runs = page.getByTestId("schedule-runs").locator("li");
    assert.equal(await runs.count(), 3);
    assert.match(await runs.nth(0).textContent(), /4\/4 done/);
    assert.match(await runs.nth(2).textContent(), /skipped.*under way/);
    await runs.nth(0).locator(".schedule-outcome__rollout").click();
    assert.match(await heading(page), /^Rollout /);
    await close();
  });

  test("an action run on a host joins the timeline", async () => {
    const { page, close } = await open("/targets/lab-3");
    await act(page.getByTestId("host-actions"), "Upgrade packages common");
    await page.getByRole("status").filter({ hasText: "Upgrade packages started on lab-3" }).waitFor();
    await page.getByRole("link", { name: "Rollouts", exact: true }).first().click();
    const run = page.locator('.gitlog__item--action[data-action="run"]').first();
    await eventually(async () => assert.match(await run.textContent(), /Upgrade packages.*on lab-3/));
    await close();
  });

  test("a proposed rollout that needs approval offers Review", async () => {
    const { page, close } = await open("/rollouts", { flags: "awaiting" });
    const review = page.locator(".gitlog__item").first().getByRole("link", { name: "Review…" });
    await review.waitFor();
    assert.equal(await page.locator(".marker", { hasText: "Running" }).count(), 0);
    await review.click();
    assert.equal(await heading(page), "Rollout #42");
    await close();
  });

  test("the old revisions address lands on rollouts", async () => {
    const { page, close } = await open("/revisions");
    await page.waitForURL(/\/rollouts(\?.*)?$/);
    assert.equal(await heading(page), "Rollouts");
    await close();
  });

  test("targets list pending registrations first, then the worst, of every driver, and narrow", async () => {
    const { page, close } = await open("/targets");
    assert.equal(await heading(page), "Targets");
    const rows = page.getByTestId("targets-table").locator("tbody tr");
    await rows.first().waitFor();
    assert.equal(await rows.first().getAttribute("data-host"), "rpi-new");
    assert.equal(await rows.nth(1).getAttribute("data-state"), "failed");
    const row = (id) => page.getByTestId("targets-table").locator(`tr[data-host="${id}"]`);
    await eventually(async () => assert.match(await row("home").textContent(), /terraform, served by pi-1/));
    assert.match(await row("home-nomad").textContent(), /nomad, served by pi-1, 3 of its 4 machines in Buckle/);
    assert.match(await row("lab-nomad").textContent(), /nomad, no agent serves it/);
    await page.getByTestId("target-drivers").getByRole("radio", { name: "host" }).click();
    await eventually(async () => assert.equal(await rows.count(), 27));
    await page.getByRole("link", { name: /^failed/ }).click();
    await eventually(async () => assert.equal(await rows.count(), 2));
    assert.match(page.url(), /show=failed/);
    await page.getByRole("combobox", { name: "Search targets" }).fill("hz-");
    await eventually(async () => assert.equal(await rows.count(), 1));
    await close();
  });

  test("plugins say what they offer, what they serve and who they are", async () => {
    const { page, close } = await open("/targets");
    await page.getByTestId("targets-view").getByRole("radio", { name: "Plugins" }).click();
    const plugin = (name) => page.getByTestId("plugins-table").locator(`tr[data-plugin="${name}"]`);
    await eventually(async () => assert.match(await plugin("pi-1").textContent(), /host.*terraform.*home-nomad/s));
    // One that serves nothing yet says how a target selects it.
    assert.match(await plugin("buckle-unifi").textContent(), /unifi.*served_by: plugin\.subject == "default\/buckle-unifi".*nomad\.home\.example/s);
    assert.match(page.url(), /view=plugins/);
    await close();
  });

  test("units list each once, whatever its driver, and a unit its targets", async () => {
    const { page, close } = await open("/units");
    assert.equal(await heading(page), "Units");
    const rows = page.getByTestId("units-table").locator("tbody tr");
    await rows.first().waitFor();
    assert.equal(await rows.first().getAttribute("data-state"), "failed", "the worst first");
    await page.getByTestId("unit-drivers").getByRole("radio", { name: "nomad" }).click();
    await eventually(async () => assert.equal(await rows.count(), 5));
    const paste = page.locator('tr[data-unit="nomad/paste"]');
    assert.match(await paste.textContent(), /on 2 targets/);
    await page.getByRole("combobox", { name: "Search units" }).fill("pas");
    await eventually(async () => assert.equal(await rows.count(), 1));
    await paste.locator("td").nth(1).click();
    assert.equal(await heading(page), "nomad/paste");
    // A row for each target it is on, opening and closing like the target's own.
    const placements = page.getByTestId("placements");
    await eventually(async () => {
      const hosts = await placements.locator("tbody tr[data-unit]").evaluateAll((els) => els.map((e) => e.dataset.host));
      assert.deepEqual(hosts.sort(), ["home-nomad", "lab-nomad"]);
    });
    const home = placements.locator('tr[data-detail-of="paste"][data-host="home-nomad"]');
    await placements.locator('tr[data-unit="nomad/paste"][data-host="home-nomad"]', { hasText: "passing" }).waitFor();
    const wasOpen = await home.count();
    await placements.locator('tr[data-unit="nomad/paste"][data-host="home-nomad"]').click();
    await eventually(async () => assert.equal(await home.count(), 1 - wasOpen));
    // Its rollout is a link away.
    await page.locator(".page-head").getByRole("link", { name: /^rollout / }).click();
    assert.match(await heading(page), /^Rollout /);
    await close();
  });

  test("long lists come a page at a time, and a link finds a target past the first", async () => {
    const { page, close } = await open("/units?target=home-nomad", { flags: "many" });
    const rows = page.getByTestId("units-table").locator("tbody tr");
    await page.getByTestId("on-target").getByText("home-nomad").waitFor();
    await eventually(async () => assert.equal(await rows.count(), 100));
    await page.getByRole("button", { name: "Show more" }).click();
    await eventually(async () => assert.ok((await rows.count()) > 120));
    assert.equal(await page.getByRole("button", { name: "Show more" }).count(), 0);
    await page.getByTestId("on-target").getByRole("button", { name: "Show all" }).click();
    await page.getByRole("combobox", { name: "Search units" }).fill("everywhere");
    await page.locator('tr[data-unit="nomad/everywhere"]').getByText("on 120 targets").waitFor();
    await close();

    const far = await open("/units/nomad/everywhere?target=edge-115", { flags: "many" });
    const placements = far.page.getByTestId("placements");
    await placements.locator('tr[data-unit="nomad/everywhere"][data-host="edge-115"]').waitFor();
    await far.close();
  });

  test("a drifted unit shows what was changed and is repaired from its own page", async () => {
    const { page, close } = await open("/units/host/common?target=hz-3");
    const row = page.getByTestId("placements").locator('tr[data-detail-of="common"][data-host="hz-3"]');
    await row.getByText("vm.swappiness = 60").waitFor();
    await act(page.getByTestId("unit-actions"), "Repair…");
    const dialog = page.getByRole("alertdialog", { name: /Repair host\/common/ });
    await dialog.getByRole("button", { name: "Plan the repair" }).click();
    await page.waitForURL(/\/rollouts\/43$/);
    await page.getByTestId("rollout-repair").getByText("host/common").waitFor();
    await close();
  });

  test("a host's unit has a page like any other, and a link opens it at one target", async () => {
    const { page, close } = await open("/targets/hz-3");
    await page.locator('#units tr[data-unit="host/common"]').getByRole("link", { name: "host/common" }).click();
    assert.equal(await heading(page), "host/common");
    assert.match(page.url(), /target=hz-3/);
    await page.getByTestId("placements").locator('tr[data-detail-of="common"][data-host="hz-3"]').waitFor();
    assert.equal(await page.getByTestId("placements").locator("tr[data-detail-of]").count(), 1);
    await close();
  });

  test("a unit whose last apply was cut off is unlocked from its page, with a reason", async () => {
    const { page, close } = await open("/units/nomad/paste", { flags: "unit=locked" });
    const note = page.getByTestId("unit-locked");
    assert.match(await note.textContent(), /Its last apply on \S+ was cut off/);
    await note.getByRole("button", { name: "Unlock…" }).click();
    const dialog = page.getByRole("alertdialog");
    const confirm = dialog.getByRole("button", { name: "Unlock paste" });
    await dialog.getByRole("textbox", { name: /Reason/ }).fill("looked at it");
    assert.ok(await confirm.isDisabled(), "its name is asked for");
    await dialog.getByRole("textbox").last().fill("paste");
    await confirm.click();
    await eventually(async () => assert.equal(await note.count(), 0));
    await close();
  });

  test("a Terraform target lists the agents that can serve it and its units", async () => {
    const { page, close } = await open("/targets/home");
    await page.getByTestId("terraform-target").waitFor();
    assert.match(await page.getByTestId("serving").textContent(), /nas-1.*has no OpenTofu.*pi-1.*OpenTofu 1\./s);
    await page.locator('tr[data-unit="terraform/grey-site"] td').nth(2).click();
    assert.equal(await heading(page), "terraform/grey-site");
    await close();
  });

  test("a cluster shows its units with their health, the latest run and the agents able to act for it", async () => {
    const { page, close } = await open("/targets/home-nomad");
    assert.equal(await heading(page), "home-nomad");
    for (const panel of ["Details", "Labels", "Units", "Recent runs"]) {
      await page.getByRole("heading", { name: panel, exact: true }).waitFor();
    }
    // Health and the latest run live in the Units card, not cards of their own.
    for (const panel of ["Health", "Latest run", "Notes"]) {
      assert.equal(await page.locator(".yi-panel__title", { hasText: new RegExp(`^${panel}$`) }).count(), 0, panel);
    }
    // Actions are each unit's own, on its row, not in the page's head.
    assert.equal(await page.locator(".page-head").getByRole("button", { name: /Restart/ }).count(), 0);
    // Notes sit under the details.
    const summary = page.locator(".panel", { has: page.getByRole("heading", { name: "Details", exact: true }) });
    await summary.getByRole("textbox", { name: "Notes" }).waitFor();
    // The agents that its served_by selects, the one that does marked.
    const serving = page.getByTestId("serving");
    assert.equal(await serving.locator("li").count(), 4);
    assert.match(await serving.locator('li[data-host="pi-1"]').textContent(), /serves it now/);
    assert.match(await page.getByTestId("served-by").textContent(), /pi-1.*reaches the cluster · watched \d+m ago/s);
    assert.equal(await page.getByText("Would land in").count(), 0);

    const units = page.getByTestId("units");
    const atuin = units.locator('tr[data-unit="nomad/atuin"]');
    assert.equal(await atuin.getAttribute("data-state"), "deploying");
    assert.match(await atuin.getByTestId("unit-progress").textContent(), /server 1\/2 healthy/);
    assert.match(await atuin.getByTestId("unit-run").textContent(), /running/);
    // No Jobs column: a job links into the cluster's UI from its resource row.
    assert.equal(await units.getByRole("columnheader", { name: "Jobs" }).count(), 0);
    const link = units
      .locator('tr[data-detail-of="atuin"] .run-step[data-resource="nomad.job[default/atuin]"]')
      .getByRole("link", { name: "Open default/atuin in the cluster's UI" });
    assert.equal(await link.getAttribute("href"), "https://nomad.home.example:4646/ui/jobs/atuin@default");
    const postgresql = units.locator('tr[data-unit="nomad/postgresql"]');
    assert.equal(await postgresql.getAttribute("data-state"), "running");
    assert.match(await postgresql.getByTestId("unit-checks").textContent(), /1 of 1 check passing/);
    assert.match(await units.locator('tr[data-unit="nomad/grey"]').textContent(), /no longer selected/);
    // The unit being applied starts open on its checks, the run's steps and its resources;
    // a closed row's detail is not in the page.
    const detail = units.locator('tr[data-detail-of="atuin"]');
    await detail.waitFor();
    assert.equal(await detail.locator(".checks__item").count(), 2);
    await detail.locator('.run-step[data-step="nomad.job[default/atuin]"]').waitFor();
    await detail.locator('.run-step[data-resource="nomad.job[default/atuin]"]').waitFor();
    await atuin.click();
    await eventually(async () => assert.equal(await detail.count(), 0));
    assert.equal(await units.locator('tr[data-detail-of="postgresql"]').count(), 0);
    await postgresql.click();
    await units.locator('tr[data-detail-of="postgresql"] .checks__item').first().waitFor();
    // An older run from the list replaces what the card shows.
    await page.locator("tr[data-run] button", { hasText: "Report" }).last().click();
    await page.getByRole("button", { name: "Show the newest" }).waitFor();
    assert.match(await postgresql.getByTestId("unit-run").textContent(), /unchanged/);
    assert.ok(!(await offered(page.getByTestId("cluster-actions"))).menu.includes("Remove…"), "declared in buckle.yaml");
    await close();
  });

  test("a cluster is served from another agent, and the host serving it says so", async () => {
    const { page, close } = await open("/targets/pi-1");
    await page.locator(".page-head").getByRole("link", { name: "serves home-nomad" }).click();
    assert.equal(await heading(page), "home-nomad");
    await page.getByRole("button", { name: "Serve from another agent…" }).click();
    const dialog = page.getByRole("alertdialog");
    const to = dialog.getByTestId("serve-from");
    const target = await to.locator("option").nth(1).getAttribute("value");
    await to.selectOption(target);
    await dialog.getByRole("button", { name: "Serve from another agent" }).click();
    await eventually(async () => assert.match(await page.getByTestId("served-by").textContent(), new RegExp(target)));
    assert.match(await page.getByTestId("serving").locator(`li[data-host="${target}"]`).textContent(), /serves it now/);
    await close();
  });

  test("a cluster that no agent serves says so", async () => {
    const { page, close } = await open("/targets/lab-nomad");
    assert.equal(await heading(page), "lab-nomad");
    const grafana = page.getByTestId("units").locator('tr[data-unit="nomad/grafana"]');
    assert.equal(await grafana.getAttribute("data-state"), "not-applied-yet");
    assert.match(await page.getByTestId("serving").textContent(), /No active agent matches/);
    // Added through the API, so it can be forgotten; a declared one cannot.
    assert.ok((await offered(page.getByTestId("cluster-actions"))).menu.includes("Remove…"));
    await close();
  });

  test("a host shows facts, its units with health and blueprint, drift and runs", async () => {
    const { page, close } = await open("/targets/hz-3");
    assert.equal(await heading(page), "hz-3");
    for (const panel of ["Details", "Labels", "Units", "Drift", "Recent runs", "Facts"]) {
      await page.getByRole("heading", { name: panel, exact: true }).waitFor();
    }
    const titles = await page.locator(".yi-panel__title").allTextContents();
    assert.ok(titles.indexOf("Drift") < titles.indexOf("Units"), "drift reads before the modules");
    // A module with drift starts open, tagging each resource for cleanup or not.
    const swappiness = page.locator("#units .run-step[data-resource='sysctl.param[vm.swappiness]']");
    await swappiness.waitFor();
    assert.match(await swappiness.textContent(), /keep/);
    // Each check reads once, with a mark per recent rollout.
    const nomad = page.locator('#units tr[data-unit="host/nomad"]');
    if ((await page.locator('#units tr[data-detail-of="nomad"]').count()) === 0) await nomad.click();
    const api = page.locator('.checks__item[data-check="nomad/api"]');
    assert.equal(await api.count(), 1);
    assert.equal(await api.locator(".check-history__epoch").count(), 3);
    // Secrets are only ever tokens.
    const drift = await page.locator(".drift").last().textContent();
    assert.match(drift, /«secret:nomad_server@3f9a»/);
    // Collapsed facts are not in the page until opened.
    assert.doesNotMatch(await page.locator(".tree").textContent(), /distribution/);
    await page.locator(".tree summary", { hasText: "os" }).click();
    assert.match(await page.locator(".tree").textContent(), /distribution/);
    await close();
  });

  test("commit cards re-flow long messages and credit their co-authors", async () => {
    const { page, close } = await open("/rollouts");
    const squash = page.locator(".gitlog__item").first();
    const body = squash.locator(".commit__body");
    await body.waitFor();
    // Trailers never show as text; a long body shows its start until expanded.
    assert.doesNotMatch(await page.locator(".gitlog").textContent(), /Co-Authored-By|Claude-Session|Signed-off-by/i);
    assert.doesNotMatch(await body.textContent(), /support bundle/);
    await body.getByRole("button", { name: "Read more…" }).click();
    assert.match(await body.textContent(), /support bundle/);
    assert.match(await body.locator("pre").textContent(), /vault kv get/);
    assert.match(page.url(), /\/rollouts(\?.*)?$/, "expanding stays on the page");
    await body.getByRole("button", { name: "Show less" }).click();
    assert.doesNotMatch(await body.textContent(), /support bundle/);
    // Each author (co-authors and sign-offs) once, Claude last with its
    // spark and its sessions on hover.
    const meta = squash.locator(".commit__meta");
    assert.match(await meta.textContent(), /Alice Operator.*Bob Builder.*Carol Reviewer.*Claude/);
    assert.equal(await meta.locator(".avatar--claude").count(), 1);
    await meta.locator(".commit__author", { hasText: "Claude" }).hover();
    await eventually(async () =>
      assert.equal(await page.locator('.tip__pop a[href*="claude.ai/code/session_"]').count(), 2),
    );
    // One session: Claude's entry links straight to it; a short body has no toggle.
    const stable = page.locator(".gitlog__item--stable");
    assert.match(await stable.locator("a.commit__author").getAttribute("href"), /session_01DemoCaddyUpstream$/);
    assert.equal(await stable.getByRole("button", { name: "Read more…" }).count(), 0);
    await close();
  });

  test("rollouts show validation errors for a rejected commit", async () => {
    const { page, close } = await open("/rollouts");
    assert.equal(await heading(page), "Rollouts");
    const rejected = page.locator(".gitlog__item--rejected");
    await rejected.waitFor();
    assert.match(await rejected.textContent(), /unknown field `task`/);
    // A rejected commit offers nothing to do; an older valid one offers a rollback.
    await page.getByRole("button", { name: "Rollback…", exact: true }).first().waitFor();
    // A valid commit carries a check; the commit card itself opens its rollout.
    const rolled = page.locator(".gitlog__item", { has: page.locator(".commit--link") }).first();
    await rolled.locator('.commit__status[aria-label="valid"]').waitFor();
    const meta = await rolled.locator(".commit__meta").boundingBox();
    await page.mouse.click(meta.x + 4, meta.y + meta.height / 2);
    assert.match(await heading(page), /^Rollout /);
    await close();
  });

  test("the stable revision's latest rollout offers a repair, which goes back to it", async () => {
    const { page, close } = await open("/rollouts/41");
    assert.equal((await offered(page.getByTestId("rollout-controls"))).face, "Repair…");
    await act(page.getByTestId("rollout-controls"), "Repair…");
    const dialog = page.getByRole("alertdialog", { name: /Repair everything/ });
    await dialog.getByRole("button", { name: "Plan the repair" }).click();
    await page.waitForURL(/\/rollouts\/43$/);
    await page.getByTestId("rollout-repair").getByText("everything").waitFor();
    assert.equal(await page.getByRole("button", { name: "Repair…" }).count(), 0);
    await close();
  });

  test("the overview keeps the running rollout while a newer one waits behind it", async () => {
    const { page, close } = await open("/rollouts");
    await page.getByRole("button", { name: "Rollback…", exact: true }).first().click();
    const dialog = page.getByRole("alertdialog", { name: /Roll the fleet back/ });
    const typed = (await dialog.getByRole("button", { name: /Roll back to/ }).textContent()).replace("Roll back to", "").trim();
    await dialog.getByRole("textbox", { name: /Type/ }).fill(typed);
    await dialog.getByRole("button", { name: /Roll back to/ }).click();
    await page.locator(".page-head .standing", { hasText: "Queued" }).waitFor();
    await page.getByRole("link", { name: "Overview" }).first().click();
    const card = page.locator(".overview__rollout");
    await eventually(async () => assert.equal((await card.locator(".commit__rollout").textContent()).trim(), "#42"));
    await close();
  });

  test("audit filters with a checked filt-rs expression kept in the URL", async () => {
    const { page, close } = await open("/audit");
    assert.equal(await heading(page), "Audit");
    await page.getByTestId("audit-table").waitFor();
    const all = await page.locator("tbody tr").count();
    assert.ok(all >= 10);
    const box = page.getByRole("combobox", { name: "Filter the audit log" });
    await box.fill('actor == "alice" &&');
    await page.getByRole("banner").getByRole("alert").waitFor();
    await box.fill('action startswith "rollout."');
    await eventually(async () =>
      assert.equal(new URL(page.url()).searchParams.get("filter"), 'action startswith "rollout."'),
    );
    await eventually(async () => {
      const actions = await page.locator("tbody tr td:nth-child(3)").allTextContents();
      assert.ok(actions.length > 0 && actions.length < all);
      assert.ok(actions.every((a) => a.startsWith("rollout.")), actions.join());
    });
    // A click on a value narrows the filter by it.
    await page.locator("tbody tr td:nth-child(2) button", { hasText: "bob" }).first().click();
    await eventually(async () => assert.equal(await box.inputValue(), 'action startswith "rollout." && actor == "bob"'));
    await close();
  });

  test("audit hides rollout progress until asked, and keeps the choice in the URL", async () => {
    const { page, close } = await open("/audit");
    await page.getByTestId("audit-table").waitFor();
    const actions = () => page.locator("tbody tr td:nth-child(3)").allTextContents();
    assert.ok(!(await actions()).includes("rollout.host.applying"), "progress is hidden by default");
    await page.getByTestId("audit-progress").check();
    await eventually(async () => assert.ok((await actions()).includes("rollout.host.applying")));
    assert.equal(new URL(page.url()).searchParams.get("progress"), "true");
    await page.getByTestId("audit-progress").uncheck();
    await eventually(async () => assert.ok(!(await actions()).includes("rollout.host.applying")));
    await close();
  });

  test("the sidebar links to the documentation site", async () => {
    const { page, close } = await open("/");
    const docs = page.getByRole("navigation", { name: "Sections" }).getByRole("link", { name: "Documentation" });
    assert.equal(await docs.getAttribute("href"), "https://buckle.sierrasoftworks.com");
    assert.equal(await docs.getAttribute("target"), "_blank");
    await close();
  });

  test("an unknown address is the not-found page, and deep links load directly", async () => {
    const { page, close } = await open("/no/such/page");
    await page.getByText("Nothing here").waitFor();
    await close();
    const deep = await open("/targets/pi-5");
    assert.equal(await heading(deep.page), "pi-5");
    await deep.close();
  });
});

describe("empty and not-permitted states", () => {
  test("an empty fleet says what to do next on every page", async () => {
    for (const [path, text] of [
      ["/", "No stages yet"],
      ["/targets", "No targets yet"],
      ["/units", "No units yet"],
      ["/rollouts", "No revisions yet"],
      ["/schedules", "No schedules"],
      ["/audit", "Nothing audited yet"],
    ]) {
      const { page, close } = await open(path, { flags: "empty" });
      await page.getByText(text).waitFor();
      await close();
    }
  });

  test("a read-only user sees no admin actions", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "role=viewer" });
    await page.getByTitle("Approving needs an administrator").waitFor();
    for (const name of ["Approve cloud…", "Pause", "Abort…"]) {
      assert.equal(await page.getByRole("button", { name }).count(), 0, name);
    }
    await page.goto(page.url().replace("/rollouts/42", "/targets/pi-1"));
    await page.getByRole("heading", { name: "Labels", exact: true }).waitFor();
    assert.equal(await page.getByTestId("host-actions").count(), 0);
    assert.equal(await page.getByRole("button", { name: "Add label" }).count(), 0);
    await close();
  });

  test("loading states show while the server answers", async () => {
    const { page, close } = await open("/targets", { flags: "slow" });
    await page.getByText("Loading targets…").waitFor();
    await page.getByTestId("targets-table").waitFor();
    await close();
  });
});
