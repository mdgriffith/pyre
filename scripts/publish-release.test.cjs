const { test } = require("node:test");
const assert = require("node:assert/strict");
const fs = require("node:fs");
const os = require("node:os");
const path = require("node:path");
const crypto = require("node:crypto");
const publish = require("./publish-release.cjs");

function fixture(t, pages = [[]]) {
  const original = process.cwd();
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), "pyre-release-test-"));
  process.chdir(directory);
  t.after(() => {
    process.chdir(original);
    fs.rmSync(directory, { recursive: true });
  });
  fs.mkdirSync(".artifacts/release", { recursive: true });
  fs.mkdirSync("docs/releases", { recursive: true });
  fs.writeFileSync("docs/releases/version-0.4.2.md", "Release notes");
  for (const name of [
    "pyre-Linux-x86_64-musl.tar.gz", "pyre-Windows-x86_64.zip",
    "pyre-Darwin-aarch64.tar.gz", "pyre-client-0.4.2.tgz",
    "pyre-core-0.4.2.tgz", "pyre-server-0.4.2.tgz",
  ]) fs.writeFileSync(`.artifacts/release/${name}`, name);

  const calls = [];
  const assets = [];
  const release = { id: 123, html_url: "https://example.test/release" };
  const repos = {
    getRelease: async (params) => {
      calls.push(["get", params]);
      return { data: release };
    },
    createRelease: async (params) => {
      calls.push(["create", params]);
      return { data: release };
    },
    listReleaseAssets: () => {},
    deleteReleaseAsset: async ({ asset_id }) => {
      calls.push(["delete", asset_id]);
      assets.splice(assets.findIndex((asset) => asset.id === asset_id), 1);
    },
    uploadReleaseAsset: async (params) => {
      calls.push(["upload", params]);
      assets.push({
        id: assets.length + 1, name: params.name, size: params.data.length,
        digest: `sha256:${crypto.createHash("sha256").update(params.data).digest("hex")}`,
      });
    },
  };
  const github = {
    rest: { repos },
    graphql: async (_, { cursor }) => {
      const index = cursor === null ? 0 : Number(cursor);
      return { repository: { releases: {
        nodes: pages[index],
        pageInfo: { hasNextPage: index + 1 < pages.length, endCursor: String(index + 1) },
      } } };
    },
    paginate: async (_, params) => {
      assert.equal(params.release_id, 123);
      return assets;
    },
  };
  const args = {
    github, context: { repo: { owner: "owner", repo: "repo" }, ref: "refs/tags/version-0.4.2" },
    core: { info: () => {} },
  };
  return { args, calls, assets };
}

test("creates one draft, uploads all six assets, and verifies them", async (t) => {
  const { args, calls } = fixture(t);
  await publish(args);
  const creates = calls.filter(([name]) => name === "create");
  assert.equal(creates.length, 1);
  assert.equal(creates[0][1].draft, true);
  assert.equal(creates[0][1].body, "Release notes");
  assert.equal(calls.filter(([name]) => name === "upload").length, 6);
});

test("finds an existing release across pages and reruns without reuploading", async (t) => {
  const { args, calls } = fixture(t, [[], [{ tagName: "version-0.4.2", databaseId: 123 }]]);
  await publish(args);
  await publish(args);
  assert.equal(calls.filter(([name]) => name === "create").length, 0);
  assert.equal(calls.filter(([name]) => name === "get").length, 2);
  assert.equal(calls.filter(([name]) => name === "upload").length, 6);
});

test("refuses duplicate releases before uploading anything", async (t) => {
  const { args, calls } = fixture(t, [[
    { tagName: "version-0.4.2", databaseId: 123 },
    { tagName: "version-0.4.2", databaseId: 456 },
  ]]);
  await assert.rejects(publish(args), /Multiple releases/);
  assert.equal(calls.length, 0);
});

test("missing artifacts fail before release creation", async (t) => {
  const { args, calls } = fixture(t);
  fs.unlinkSync(".artifacts/release/pyre-core-0.4.2.tgz");
  await assert.rejects(publish(args), /ENOENT/);
  assert.equal(calls.length, 0);
});

test("detects corrupted uploads", async (t) => {
  const { args, assets } = fixture(t);
  const upload = args.github.rest.repos.uploadReleaseAsset;
  args.github.rest.repos.uploadReleaseAsset = async (params) => {
    await upload(params);
    assets.at(-1).digest = "sha256:incorrect";
  };
  await assert.rejects(publish(args), /verification failed/);
});
