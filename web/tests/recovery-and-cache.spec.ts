import { expect, test } from "@playwright/test";
import { installApiMocks } from "./api-mocks";
import { openServiceEditor } from "./service-actions";

test("读取超时可恢复，写入超时保留草稿且不自动重放", async ({ page }) => {
  await page.clock.install();
  await installApiMocks(page);
  let writes = 0;
  let offline = true;
  let finish!: () => void;
  const held = new Promise<void>(resolve => { finish = resolve; });
  await page.route("**/api/v1/tunnels", async route => {
    if (route.request().method() === "POST") writes++;
    else if (!offline) return route.fallback();
    await held;
    await route.abort();
  });
  try {
    const reading = page.waitForRequest("**/api/v1/tunnels");
    await page.goto("/#/services");
    await reading;
    await page.clock.fastForward(16000);
    await expect(page.getByRole("alert")).toContainText("请求超时");
    offline = false;
    await page.getByRole("button", { name: "重试" }).click();
    await page.evaluate(() => window.dispatchEvent(new Event("online")));
    await page.clock.fastForward(5100);
    await openServiceEditor(page);
    const form = page.getByRole("dialog", { name: "创建服务" });
    await form.getByLabel("服务名称").fill("家庭 NAS");
    await form.getByLabel("内网端口").fill("8080");
    await form.getByLabel("主机名").fill("nas");
    await form.getByRole("button", { name: "保存服务" }).click();
    await expect.poll(() => writes).toBe(1);
    await page.clock.fastForward(46000);
    await expect(form.getByRole("alert")).toContainText("请先刷新核对");
    await expect(form.getByLabel("服务名称")).toHaveValue("家庭 NAS");
    await page.evaluate(() => window.dispatchEvent(new Event("online")));
    await page.clock.fastForward(60000);
    expect(writes).toBe(1);
  } finally { finish(); }
});

test("详情缓存淘汰不影响列表筛选与重新进入", async ({ page }) => {
  const state = await installApiMocks(page);
  state.domains = Array.from({ length: 9 }, (_, i) => ({ ...state.domains[0], id: `d-${i}`, domain: `app${i}.example.com` }));
  await page.goto("/#/domains");
  await page.getByLabel("搜索域名").fill("app");
  for (const domain of state.domains) {
    await page.evaluate(id => { location.hash = `#/domains/${id}`; }, domain.id);
    await expect(page.locator(".page-slot:not([hidden]) .domain-events")).toHaveCount(1);
    await expect(page.locator(".page-slot:not([hidden])")).toContainText(domain.domain);
  }
  await expect(page.locator(".page-slot")).toHaveCount(7);
  await page.evaluate(() => { location.hash = "#/domains"; });
  await expect(page.getByLabel("搜索域名")).toHaveValue("app");
  await page.evaluate(() => { location.hash = "#/domains/d-0"; });
  await expect(page.locator(".page-slot:not([hidden])")).toContainText("app0.example.com");
});
