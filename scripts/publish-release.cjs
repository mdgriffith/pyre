const fs = require("node:fs");
const path = require("node:path");
const crypto = require("node:crypto");

module.exports = async function publish({ github, context, core }) {
  const { owner, repo } = context.repo;
  const tag = context.ref.replace(/^refs\/tags\//, "");
  if (!tag.startsWith("version-")) throw new Error(`Not a release tag: ${tag}`);
  const version = tag.slice("version-".length);
  const directory = ".artifacts/release";
  const names = [
    "pyre-Linux-x86_64-musl.tar.gz",
    "pyre-Windows-x86_64.zip",
    "pyre-Darwin-aarch64.tar.gz",
    ...["client", "core", "server"].map((name) => `pyre-${name}-${version}.tgz`),
  ];
  // Validate the complete artifact set before touching the release.
  const files = names.map((name) => {
    const data = fs.readFileSync(path.join(directory, name));
    if (!data.length) throw new Error(`Empty release asset: ${name}`);
    const digest = `sha256:${crypto.createHash("sha256").update(data).digest("hex")}`;
    return { name, data, digest };
  });
  const body = fs.readFileSync(`docs/releases/${tag}.md`, "utf8");

  // REST's tag/list lookup can omit drafts. GraphQL exposes them; once found,
  // address the release by ID, never by its temporary "untagged-..." URL.
  const matches = [];
  let cursor = null;
  do {
    const result = await github.graphql(`
      query($owner: String!, $repo: String!, $cursor: String) {
        repository(owner: $owner, name: $repo) {
          releases(first: 100, after: $cursor) {
            nodes { databaseId tagName }
            pageInfo { hasNextPage endCursor }
          }
        }
      }
    `, { owner, repo, cursor });
    const releases = result.repository.releases;
    matches.push(...releases.nodes.filter((release) => release.tagName === tag));
    cursor = releases.pageInfo.hasNextPage ? releases.pageInfo.endCursor : null;
  } while (cursor);
  if (matches.length > 1) {
    throw new Error(`Multiple releases exist for ${tag}; consolidate them before retrying.`);
  }
  const release = matches.length
    ? (await github.rest.repos.getRelease({
        owner, repo, release_id: matches[0].databaseId,
      })).data
    : (await github.rest.repos.createRelease({
        owner, repo, tag_name: tag, name: tag, body, draft: true,
      })).data;

  // Reruns reuse the same draft (or published release) without changing its
  // title, notes, or publication status. Already verified assets stay intact.
  const params = { owner, repo, release_id: release.id };
  const existing = await github.paginate(github.rest.repos.listReleaseAssets, params);
  for (const file of files) {
    const previous = existing.find((asset) => asset.name === file.name);
    if (previous?.digest === file.digest && previous.size === file.data.length) continue;
    if (previous) {
      await github.rest.repos.deleteReleaseAsset({ owner, repo, asset_id: previous.id });
    }
    await github.rest.repos.uploadReleaseAsset({
      ...params, name: file.name, data: file.data,
      headers: { "content-type": "application/octet-stream" },
    });
  }
  const uploaded = await github.paginate(github.rest.repos.listReleaseAssets, params);
  for (const file of files) {
    const asset = uploaded.find((asset) => asset.name === file.name);
    if (asset?.digest !== file.digest || asset.size !== file.data.length) {
      throw new Error(`Release asset verification failed: ${file.name}`);
    }
  }
  core.info(`Verified all ${files.length} assets on release ${release.id}: ${release.html_url}`);
};
