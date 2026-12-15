import { expect, test } from "@playwright/test";
import { installApiMocks } from "./api-mocks";

test("设备模式失败保留草稿，采样区分业务流和备用通道 @mobile", async ({ page }) => {
  const state = await installApiMocks(page);
  Object.assign(state.tunnels[0], { compression_enabled: true, ipv6_direct_enabled: true, direct_status: { status: "fallback" } });
  const value = { mode: null, supported: true, online: true, nodes: { local: { name: "内置节点", rtt_ms: 26 } }, sampled_at: Math.floor(Date.now()/1000), report: { local_mode: "auto", effective_mode: "auto", links: [{ node_id: "local", tcp_lanes: 2, quic: "ready", quic_rtt_ms: 29, flows: [{ service_id: "t-1", quic: true, compressed: true }, { service_id: "other", quic: false, compressed: false }] }] } };
  let fail = true;
  await page.route("**/api/v1/devices/a-1/transport", route => {
    if (route.request().method() === "PUT") {
      expect(route.request().headers()["x-nexo-csrf"]).toBe("test-csrf");
      expect(route.request().postDataJSON()).toEqual({ mode: "tcp" });
      if (fail) return route.fulfill({status: 500, json: {error: "保存策略失败"}});
      Object.assign(value,{mode:"tcp"});
    }
    return route.fulfill({json:value});
  });
  await page.goto("/#/agents/a-1");
  const panel = page.getByRole("region", {name:"传输设置"});
  await expect(panel).toContainText("TCP × 1 · QUIC × 1");
  await expect(panel).toContainText("29 ms");
  const select = panel.getByRole("combobox");
  await select.selectOption("tcp");
  await panel.getByRole("button",{name:"保存模式"}).click();
  await expect(panel).toContainText("保存策略失败");
  await expect(select).toHaveValue("tcp");
  fail=false;
  await panel.getByRole("button",{name:"保存模式"}).click();
  await expect(panel).toContainText("等待设备确认");
  expect(await panel.evaluate(e=>e.scrollWidth<=e.clientWidth)).toBeTruthy();
  await page.goto("/#/services/t-1");
  const modal=page.getByRole("dialog");
  await expect(modal).toContainText("已回退 IPv4");
  await expect(modal).toContainText("已协商 1/1");
  await expect(modal).not.toContainText("TCP × 1");
});

test("服务器关闭 IPv6 探测时同步关闭自动回退 @mobile", async ({page})=>{
  const state=await installApiMocks(page);
  Object.assign(state.serverSettings,{direct_probe:{enabled:false,failover:false}});
  await page.goto("/#/settings/server");
  const probe=page.getByRole("switch",{name:"IPv6 公网探测"});
  const fallback=page.getByRole("switch",{name:"IPv6 自动故障回退"});
  await expect(fallback).toBeDisabled();
  await probe.check();await fallback.check();
  await page.getByRole("button",{name:"保存设置"}).click();
  await expect(page.getByText("设置已保存。",{exact:true})).toBeVisible();
  await page.reload();await expect(fallback).toBeChecked();
  await probe.uncheck();await expect(fallback).not.toBeChecked();await expect(fallback).toBeDisabled();
  await page.getByRole("button",{name:"保存设置"}).click();
  await expect.poll(()=>state.serverSettings).toMatchObject({direct_probe:{enabled:false,failover:false}});
});
