import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createClient } from "@libsql/client";
import { init } from "@pyre/server/wasm";
import { applyFinalizedMigrations, initPreservedDatabase, inspectDatabasePolicy } from "@pyre/server/schema";
import { databases as baseline } from "./baseline/databases";
import { databases as unusedAdded } from "./unused_added/databases";
import { databases as unusedChanged } from "./unused_changed/databases";
import { databases as referencedChanged } from "./referenced_changed/databases";
import { databases as permissionChanged } from "./permission_changed/databases";
import { databases as retirementChanged } from "./retirement_changed/databases";

await init();

async function initialize(name: string, databaseName = "typescript") {
    const path = `${name}/${databaseName}.db`;
    const db = createClient({ url: `file:${path}` });
    const bundle = JSON.parse(readFileSync(`${name}/bundle.json`, "utf8"));
    await initPreservedDatabase(db, "App", [bundle]);
    assert.equal(await inspectDatabasePolicy(db, "App"), "preserved");
    await db.execute({
        sql: "insert into notes (id, owner, title, state) values (1, ?, 'keep me', 'Current')",
        args: [name === "referenced_changed" ? 42 : "01900000-0000-7000-8000-000000000001"],
    });
    return { db, path };
}

const { db, path } = await initialize("baseline");
const physicalSchema = (await db.execute("select sql from sqlite_master where name = 'notes'")).rows;
const before = readFileSync(path);
const rowSql = "select rowid as row_id, * from notes order by id";
try {
    for (let i = 0; i < 2; i++) {
        for (const generated of [baseline, unusedAdded, unusedChanged]) {
            assert.equal(await generated.App.ensureDatabase(db), "up-to-date");
        }
    }
    assert.deepEqual(readFileSync(path), before, "startup must be read-only");

    for (const [name, generated] of [
        ["referenced_changed", referencedChanged],
        ["permission_changed", permissionChanged],
        ["retirement_changed", retirementChanged],
    ] as const) {
        await assert.rejects(() => generated.App.ensureDatabase(db), /finalized migrations/i);
        assert.deepEqual(readFileSync(path), before, "rejection must be read-only");
        const matching = await initialize(name);
        try {
            if (name !== "referenced_changed") {
                assert.deepEqual(
                    (await matching.db.execute("select sql from sqlite_master where name = 'notes'")).rows,
                    physicalSchema,
                    "permission/retirement changes must exercise metadata-only incompatibility",
                );
            }
            const matchingBefore = readFileSync(matching.path);
            assert.equal(await generated.App.ensureDatabase(matching.db), "up-to-date");
            await assert.rejects(() => baseline.App.ensureDatabase(matching.db), /finalized migrations/i);
            assert.deepEqual(readFileSync(matching.path), matchingBefore);
        } finally {
            matching.db.close();
        }
    }

    for (const [name, generated] of [
        ["permission_changed", permissionChanged],
        ["retirement_changed", retirementChanged],
    ] as const) {
        const upgrading = await initialize("baseline", `typescript-upgrade-${name}`);
        try {
            await upgrading.db.execute(
                "insert into notes (id, owner, title, state) values " +
                "(2, '01900000-0000-7000-8000-000000000001', 'historical', 'Legacy')",
            );
            const rows = (await upgrading.db.execute(rowSql)).rows;
            assert.deepEqual(
                rows.map(({ row_id, id, owner, title, state }) => [row_id, id, owner, title, state]),
                [
                    [1, 1, "01900000-0000-7000-8000-000000000001", "keep me", "Current"],
                    [2, 2, "01900000-0000-7000-8000-000000000001", "historical", "Legacy"],
                ],
                "the populated upgrade fixture must actually contain active and historical rows",
            );
            const bytes = readFileSync(upgrading.path);
            assert.equal(await baseline.App.ensureDatabase(upgrading.db), "up-to-date");
            await assert.rejects(() => generated.App.ensureDatabase(upgrading.db), /finalized migrations/i);
            assert.deepEqual(readFileSync(upgrading.path), bytes);
            const bundles = JSON.parse(readFileSync(`${name}/history.json`, "utf8"));
            const outcomes = await applyFinalizedMigrations(upgrading.db, "App", { bundles });
            assert.deepEqual(outcomes.map(step => step.outcome), ["already-applied", "applied"]);
            assert.deepEqual((await upgrading.db.execute(rowSql)).rows, rows, "upgrade must preserve values and rowids");
            assert.deepEqual(
                (await upgrading.db.execute("select sql from sqlite_master where name = 'notes'")).rows,
                physicalSchema,
            );
            assert.equal(
                (await upgrading.db.execute("select head from _pyre_finalized_schema")).rows[0].head,
                JSON.parse(bundles[1].manifest).hash,
            );
            const after = readFileSync(upgrading.path);
            for (let i = 0; i < 2; i++) {
                assert.equal(await generated.App.ensureDatabase(upgrading.db), "up-to-date");
                await assert.rejects(() => baseline.App.ensureDatabase(upgrading.db), /finalized migrations/i);
            }
            assert.deepEqual(
                (await applyFinalizedMigrations(upgrading.db, "App", { bundles })).map(step => step.outcome),
                ["already-applied", "already-applied"],
            );
            assert.deepEqual(readFileSync(upgrading.path), after);
            upgrading.db.close();
            const restarted = createClient({ url: `file:${upgrading.path}` });
            try {
                assert.equal(await generated.App.ensureDatabase(restarted), "up-to-date");
                assert.deepEqual((await restarted.execute(rowSql)).rows, rows);
                assert.deepEqual(readFileSync(upgrading.path), after);
            } finally {
                restarted.close();
            }
        } finally {
            upgrading.db.close();
        }
    }
} finally {
    db.close();
}

const reopened = createClient({ url: `file:${path}` });
try {
    assert.equal(await baseline.App.ensureDatabase(reopened), "up-to-date");
    assert.deepEqual(readFileSync(path), before);
} finally {
    reopened.close();
}
