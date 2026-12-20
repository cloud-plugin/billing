// Run via core.py with a short-lived local test issuer. The browser never
// receives the gateway token, PostgreSQL DSN or an external endpoint.
import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { writeFileSync } from "node:fs";
const [cloud, coreOrigin, directory] = process.argv.slice(2);
assert.match(coreOrigin, /^http:\/\/127\.0\.0\.1:[0-9]+$/);
const accessToken = (await Bun.stdin.text()).trim();
const {createOperator} = await import(cloud + "/apps/operator/server.ts");
const {loadConfig, sealCookie, now} = await import(cloud + "/apps/console/auth.ts");
const {chromium} = await import(cloud + "/node_modules/playwright/index.mjs");
const origin = "https://staff.example";
writeFileSync(directory+"/session",randomBytes(32).toString("hex"),{mode:0o600});
writeFileSync(directory+"/panel.json",JSON.stringify({
  origin, coreOrigin, basePath:"/operator", issuer:origin, clientId:"staff",
  scopes:"openid", sessionKeyFile:"session"
}));
const config=loadConfig(directory+"/panel.json");
const app=createOperator(config);
const cookie=sealCookie(config,"__Secure-spitzli-operator-session",
  {csrf:"billing-test",accessToken},now()+60,"/operator").split(";")[0];
const browser=await chromium.launch();
try {
  const page=await browser.newPage();
  page.setDefaultTimeout(6000);
  let locale="fr";
  await page.route("**/*",async route=>{
    const req=route.request();
    if(new URL(req.url()).origin!==origin)return route.abort();
    const response=await app(new Request(req.url(),{
      method:req.method(),headers:{...req.headers(),cookie,"accept-language":locale},body:req.postData()
    }));
    if(response.status===303) return route.fulfill({status:204});
    return route.fulfill({status:response.status,headers:Object.fromEntries(response.headers),
      body:Buffer.from(await response.arrayBuffer())});
  });
  const url=origin+"/operator/plugins/billing/manage?method=configure";
  await page.goto(url);
  const input=page.getByLabel("Request JSON");
  const payload=JSON.parse(await input.inputValue());
  assert.equal(payload.data.grace_days,3);
  assert.equal(payload.expected_revision,1);
  payload.data.grace_days=6;
  await input.fill(JSON.stringify(payload));
  await page.getByLabel("Confirm this operation",{exact:false}).check();
  const write=page.waitForResponse(r=>r.request().method()==="POST");
  await page.getByRole("button",{name:/Run operation/}).click();
  assert.equal((await write).status(),204);
  locale="de";
  await page.goto(url);
  const saved=JSON.parse(await page.getByLabel("Anfrage als JSON").inputValue());
  assert.equal(saved.expected_revision,2);
  assert.equal(saved.data.grace_days,6);
  assert.equal((await page.content()).includes(accessToken),false);
  console.log("Chromium EN/DE settings roundtrip through Core and Billing passed.");
} finally { await browser.close(); }
