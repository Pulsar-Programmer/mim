// Run: bun scripts/check_compare.ts
import assert from "node:assert";
import { compare, itemsOf, jparse, jstr, mergeText, sameValue } from "../src/compare";

// order, comments, timestamps and number style aren't differences
assert.equal(compare(["#Mon Jan 1\na=1\nb=2\n", "#Fri Nov 22\nb=2.0\na=1\n"], "x.properties").kind, "same");
assert.equal(compare(["fmt=plain,", "fmt=plain"], "x.properties").kind, "conflict");
assert.equal(compare(['"key"=1', "key=1"], "x.properties").kind, "combine");

// the chesttracker case: one simply has two newer settings
const older = `{\n  // saves\n  gui: {\n    size: 1,\n  },\n}\n`;
const newer = `{\n  gui: {\n    size: 1,\n  },\n  async_saving: false,\n  entity_memories: true,\n}\n`;
const c = compare([newer, older], "config/chesttracker.json5");
assert.equal(c.kind, "additive");
assert.equal(c.superset, 0);
assert.deepEqual(c.keys, ["async_saving", "entity_memories"]);
assert.equal(c.mergeable, false); // json5 is kept whole, never rewritten

// array order does matter
assert.equal(compare([`{\n a: [\n 1,\n 2,\n ],\n}`, `{\n a: [\n 2,\n 1,\n ],\n}`], "a.json5").kind, "conflict");

// flat: each side's extras combine, picks settle clashes, layout stays
const a = "x:1\ny:old\nonlyA:1\n", b = "y:new\nx:1\nonlyB:2\n";
const flat = compare([a, b], "a.txt");
assert.equal(flat.kind, "conflict");
assert.deepEqual(flat.conflicts, ["y"]);
assert.equal(mergeText([a, b], flat, "a.txt", 0, { y: 1 }), "x:1\ny:new\nonlyA:1\nonlyB:2\n");
assert.equal(mergeText([a, b], flat, "a.txt", 0), "x:1\ny:old\nonlyA:1\nonlyB:2\n");

// options.txt: the data version is never a conflict, and the highest survives
const o1 = "version:3465\nfov:0.0\n", o2 = "version:4671\nfov:0\nnewOpt:true\n";
const oc = compare([o1, o2], "options.txt");
assert.equal(oc.kind, "additive");
assert.equal(mergeText([o1, o2], oc, "options.txt", 0), "version:4671\nfov:0.0\nnewOpt:true\n");

// json merges nested settings
const j1 = `{"a":{"x":1,"y":2},"l":[1]}`, j2 = `{"a":{"x":1,"z":3},"l":[2]}`;
const jc = compare([j1, j2], "m.json");
assert.deepEqual(jc.conflicts, ["l"]);
assert.deepEqual(JSON.parse(mergeText([j1, j2], jc, "m.json", 0, { l: 1 })!), { a: { x: 1, y: 2, z: 3 }, l: [2] });

// resolving: take one clash, leave out one new setting, keep what only the target has
const into = "x:1\ny:old\nmine:1\n", other = "x:1\ny:new\nadd:1\nskip:2\n";
const rc = compare([into, other], "options.txt");
assert.equal(mergeText([into, other], rc, "options.txt", 0, { y: 1 }, new Set(["skip"])), "x:1\ny:new\nmine:1\nadd:1\n");

// resolving can also drop a setting only the saved file has
assert.equal(mergeText([into, other], rc, "options.txt", 0, { y: 1 }, new Set(["mine"])), "x:1\ny:new\nadd:1\nskip:2\n");

// list items match whatever their position or field order
const X = { ip: "x", name: "X" }, Y = { ip: "y", name: "Y" };
const where = (items: ReturnType<typeof itemsOf>) => items!.map((it) => [it.a?.at ?? null, it.b?.at ?? null]);
assert.deepEqual(where(itemsOf("l", [X, Y], [{ name: "Y", ip: "y" }, { name: "X", ip: "x" }, { ip: "z", name: "Z" }], "m.json")), [[0, 1], [1, 0], [null, 2]]);
// a repeated item matches once: the second copy is an extra
assert.deepEqual(where(itemsOf("l", ["a"], ["a", "a"], "m.json")), [[0, 0], [null, 1]]);
// an edited item still matches by its ip, so it isn't kept twice
assert.deepEqual(where(itemsOf("servers", [X], [{ ip: "x", name: "Renamed" }], "servers.dat")), [[0, 0]]);
// inventory items match by slot
const inv = itemsOf("Inventory", [{ Slot: "0b", id: "dirt" }], [{ Slot: "0b", id: "stone" }, { Slot: "1b", id: "dirt" }], "level.dat");
assert.deepEqual(where(inv), [[0, 0], [null, 1]]);
// position lists, hotbar rows, unnamed NBT items and order-only changes aren't split up
assert.equal(itemsOf("Pos", ["0.5d", "64.0d"], ["0.5d", "70.0d"], "level.dat"), null);
assert.equal(itemsOf("Pos", [0.5, 64], [0.5, 70], "m.json"), null);
assert.equal(itemsOf("0", [{ id: "a" }], [{ id: "b" }], "hotbar.nbt"), null);
assert.equal(itemsOf("l", [{ c: 1 }, { c: 1 }], [{ c: 2 }], "x.nbt"), null);
assert.equal(itemsOf("l", [X, Y], [Y, X], "m.json"), null);
// field order alone isn't a difference
assert.equal(compare([`{"l":[{"a":1,"b":2}]}`, `{"l":[{"b":2,"a":1}]}`], "m.json").kind, "same");

// numbers: 1 is 1.0, but no rounding, no leading zeros, and 1.20 isn't 1.2
assert.ok(sameValue("1", "1.0") && sameValue("-3.00", "-3"));
assert.ok(!sameValue("1234567890123456789", "1234567890123456788"));
assert.ok(!sameValue("007", "7") && !sameValue("1.20", "1.2") && !sameValue("-0", "0"));
assert.equal(compare([`{"seed":1234567890123456789}`, `{"seed":1234567890123456788}`], "m.json").kind, "conflict");

// a JSON rewrite keeps number text, BOM, CRLF and indentation
const big = '﻿{\r\n\t"seed": 1234567890123456789,\r\n\t"f": 1.0,\r\n\t"x": 1\r\n}\r\n';
const bc = compare([big, `{"seed":1234567890123456789,"f":1.0,"x":2}`], "m.json");
assert.equal(bc.kind, "conflict"); // the BOM copy still reads as JSON
assert.equal(mergeText([big, `{"x":2}`], bc, "m.json", 0, { x: 1 }), '﻿{\r\n\t"seed": 1234567890123456789,\r\n\t"f": 1.0,\r\n\t"x": 2\r\n}\r\n');
// flat files keep CRLF too
const crlf = "a:1\r\nb:2\r\n";
assert.equal(mergeText([crlf, "a:1\nb:3\n"], compare([crlf, "a:1\nb:3\n"], "o.txt"), "o.txt", 0, { b: 1 }), "a:1\r\nb:3\r\n");

// an empty object on one side doesn't hide the other side's settings
const e1 = `{"a":{}}`, e2 = `{"a":{"x":1}}`;
assert.deepEqual(JSON.parse(mergeText([e1, e2], compare([e1, e2], "m.json"), "m.json", 0)!), { a: { x: 1 } });
// a literal dotted key is separate from a nested one
const dots = [`{"a":{"b":1},"a.b":2}`, `{"a":{"b":3},"a.b":4}`];
const dc = compare(dots, "m.json");
assert.deepEqual(dc.conflicts, ["a.b", "a\\.b"]);
assert.deepEqual(JSON.parse(mergeText(dots, dc, "m.json", 0, { "a\\.b": 1 })!), { a: { b: 1 }, "a.b": 4 });
assert.equal(compare([`{"a.b":1}`, `{"a":{"b":1}}`], "m.json").kind, "combine");
assert.equal(compare([`{"v":true}`, `{"v":"true"}`], "m.json").kind, "conflict");
assert.equal(compare([`{"v":1}`, `{"v":"1"}`], "m.json").kind, "conflict");
const shape = [`{"mode":{"speed":2}}`, `{"mode":false}`];
const shapeComparison = compare(shape, "m.json");
assert.deepEqual(shapeComparison.conflicts, ["mode"]);
assert.deepEqual(JSON.parse(mergeText(shape, shapeComparison, "m.json", 0)!), { mode: { speed: 2 } });
assert.deepEqual(JSON.parse(mergeText(shape, shapeComparison, "m.json", 0, { mode: 1 })!), { mode: false });
assert.equal(compare(["gui:\n  compact: true\nserver:\n  speed: 2\n", "gui:\n  tooltip: true\n"], "x.yml").mergeable, false);
assert.equal(itemsOf("pos", jparse("[0.5,64,0.5]") as unknown[], jparse("[0.5,70,0.5]") as unknown[], "m.json"), null);
const marker = '{"\\u00011":"\\u00012","v":9007199254740993}';
assert.equal(jstr(jparse(marker)), marker);

// a list written item by item; NBT is shown as JSON but never mixed outside Resolve
const s1 = `{"servers":[{"ip":"x"},{"ip":"y"}],"k":1}`, s2 = `{"servers":[{"ip":"y"},{"ip":"z"}],"k":1}`;
const sc = compare([s1, s2], "m.json");
const keptList = new Map([["servers", [{ ip: "x" }, { ip: "z" }]]]);
assert.deepEqual(JSON.parse(mergeText([s1, s2], sc, "m.json", 0, {}, new Set(), keptList)!).servers, [{ ip: "x" }, { ip: "z" }]);
assert.equal(compare([s1, s2], "servers.dat").mergeable, false);

// big lists match quickly
const many = Array.from({ length: 5000 }, (_, i) => ({ id: `i${i}` }));
const t0 = performance.now();
itemsOf("l", many, [...many].reverse().concat([{ id: "new" }]), "m.json");
assert.ok(performance.now() - t0 < 500, "itemsOf is slow");

// unreadable stays unknown
assert.equal(compare(["a=1", null], "a.properties").kind, "unknown");
assert.ok(sameValue("1", "1.0") && !sameValue("1", "2") && !sameValue("true", "1"));
console.log("compare ok");
