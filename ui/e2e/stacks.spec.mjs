// Terraform stacks: the list and its one thing to know about each, a
// stack's page, its lock, and its plan in a rollout.

import { describe, test } from "node:test";
import { act, assert, card, eventually, heading, offered, open } from "./helpers.mjs";

const row = (page, name) => page.locator(`tr[data-stack="${name}"]`);

describe("the stacks page", () => {
  test("says where each stack stands, and opens one from its row", async () => {
    const { page, close } = await open("/stacks");
    for (const [name, want] of [
      ["dns", /waiting.*to approve once home has finished.*rollout #42/s],
      ["grey-site", /In sync/],
      ["roadmap-site", /needs you.*1 resource changed/s],
      ["schemas-site", /waiting.*Nothing applied yet/s],
    ]) {
      await eventually(async () => assert.match(await row(page, name).textContent(), want));
    }
    const runner = page.getByTestId("runners-table").locator('tr[data-runner="home"]');
    assert.match(await runner.textContent(), /nas-1.*has no OpenTofu.*pi-1.*OpenTofu 1\./s);
    await row(page, "grey-site").locator("td").nth(2).click();
    assert.equal(await heading(page), "grey-site");
    await close();
  });

  test("narrows to those that need a look", async () => {
    const { page, close } = await open("/stacks", { flags: "awaiting" });
    await page.getByTestId("stacks-view").getByRole("radio", { name: "Needs attention" }).click();
    await eventually(async () => assert.equal(await row(page, "grey-site").count(), 0));
    await row(page, "dns").waitFor();
    await row(page, "roadmap-site").waitFor();
    assert.match(page.url(), /show=attention/);
    await close();
  });
});

describe("a stack's page", () => {
  test("tells its outputs and what reads them, never a sensitive value", async () => {
    const { page, close } = await open("/stacks/dns");
    const output = (name) => page.getByTestId("stack-outputs").locator(`[data-output="${name}"]`);
    assert.match(await output("zone_ids").textContent(), /41d0b2c7e2/);
    assert.match(await output("cdn_url").textContent(), /known after apply/);
    assert.match(await output("upload_token").textContent(), /sensitive@41c7/);
    assert.equal(await output("upload_token").locator(".outputs__link").count(), 0, "nothing reads it");
    await output("zone_ids").locator(".outputs__link").hover();
    const tip = page.getByRole("tooltip");
    await tip.waitFor();
    assert.match(await tip.textContent(), /Read by.*grey-site.*schemas-site/s);
    await close();
  });

  test("lists its resources by module, those the rollout changes open, and finds one", async () => {
    const { page, close } = await open("/stacks/dns");
    const resources = page.getByTestId("stack-resources");
    await eventually(async () => assert.match(await resources.textContent(), /tracking.*delete/s));
    assert.doesNotMatch(await resources.textContent(), /verification/, "an unchanged module stays closed");
    await page.getByRole("textbox", { name: "Find a resource" }).fill("verification");
    await eventually(async () => assert.match(await resources.textContent(), /verification/));
    assert.doesNotMatch(await resources.textContent(), /tracking/);
    await close();
  });

  test("shows what drifted, and how to give it a state", async () => {
    const drifted = await open("/stacks/roadmap-site");
    const panel = drifted.page.locator(".panel", { has: drifted.page.getByRole("heading", { name: "Drift", exact: true }) });
    assert.match(await panel.textContent(), /cloudflare_dns_record\.www.*proxied = false/s);
    await drifted.close();

    const { page, close } = await open("/stacks/schemas-site");
    await act(page.getByTestId("stack-actions"), "Give it a state…");
    const dialog = page.getByRole("dialog", { name: "Give schemas-site a state" });
    assert.match(await dialog.textContent(), /buckle stack state push schemas-site/);
    await close();
  });

  test("a lock left behind is released with a reason and the stack's name", async () => {
    const { page, close } = await open("/stacks/dns", { flags: "stack=locked" });
    const banner = page.getByTestId("stack-locked");
    assert.match(await banner.textContent(), /pi-1 went offline during an apply/);
    await act(page.getByTestId("stack-actions"), "Unlock…");
    const dialog = page.getByRole("alertdialog", { name: "Unlock dns" });
    const confirm = dialog.getByRole("button", { name: "Unlock dns" });
    const reason = dialog.getByRole("textbox", { name: /Reason/ });
    const typed = dialog.getByRole("textbox").last();
    assert.ok(await confirm.isDisabled());
    await reason.fill("pi-1 is switched off");
    await typed.fill("dns");
    await eventually(async () => assert.ok(await confirm.isEnabled()));
    await typed.fill("");
    await eventually(async () => assert.ok(await confirm.isDisabled(), "its name is asked for"));
    await typed.fill("dns");
    await confirm.click();
    await page.getByRole("status").filter({ hasText: "dns is unlocked." }).waitFor();
    await eventually(async () => assert.equal(await banner.count(), 0));
    await close();
  });

  test("a viewer reads it, without its actions", async () => {
    const { page, close } = await open("/stacks/dns", { flags: "stack=locked&role=viewer" });
    await page.getByTestId("stack-locked").waitFor();
    assert.equal(await page.getByTestId("stack-actions").count(), 0);
    await close();
  });
});

describe("a stack in a rollout", () => {
  test("stands between the hosts and the workloads, its card saying what it does", async () => {
    const { page, close } = await open("/rollouts/42");
    const stage = page.locator('.stage[data-stage="cloud"]');
    const block = stage.getByTestId("stage-stacks").locator(".block");
    await block.waitFor();
    await block.hover();
    const shown = card(page, "dns");
    await eventually(async () => assert.match(await shown.textContent(), /replaces 1 resource, deletes 1/));
    assert.match(await shown.getByRole("link", { name: "Open stack" }).getAttribute("href"), /^\/stacks\/dns/);
    await close();
  });

  test("without anything new to plan it shows as done, with nothing to decide", async () => {
    const { page, close } = await open("/rollouts/42");
    const block = page.locator('.stage[data-stage="home"] .block[data-host="stack:backups"]');
    assert.match(await block.getAttribute("class"), /state--ok/);
    await block.click();
    const pane = page.locator('[data-testid="rollout-target"][data-target="stack:backups"]');
    await eventually(async () => assert.match(await pane.textContent(), /Not planned: nothing it is given changed/));
    assert.equal(await pane.getByTestId("host-actions").count(), 0);
    await close();
  });

  test("its plan is read as resources, and approved alone", async () => {
    const { page, close } = await open("/rollouts/42", { flags: "awaiting&area=dns" });
    const pane = page.getByTestId("area-pane");
    await eventually(async () =>
      assert.match(await pane.textContent(), /module\.cdn\.cloudflare_workers_script\.cdn.*script_name cannot be changed in place/s),
    );
    await pane.getByRole("button", { name: "Approve…" }).click();
    const dialog = page.getByRole("alertdialog", { name: /Approve dns/ });
    await dialog.getByRole("checkbox", { name: /I have reviewed the 2 destructive steps/ }).check();
    await dialog.getByRole("button", { name: /^Approve/ }).click();
    await dialog.waitFor({ state: "detached" });
    await eventually(async () => assert.equal(await pane.getByRole("button", { name: "Approve…" }).count(), 0));
    // The hosts of its phase still wait.
    await page.locator(".page-head").getByRole("button", { name: "Approve cloud…" }).waitFor();
    await close();
  });
});
