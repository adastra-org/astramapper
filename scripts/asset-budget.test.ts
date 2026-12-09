import { describe, expect, test } from "bun:test";
import {
  auditRows,
  evaluateBudgets,
  gateRows,
  DEFAULT_BUDGETS,
  type Budgets,
} from "./asset-budget";

const budgets: Budgets = { maxYtdBytes: 100, missingLodTriThreshold: 20 };

// map_model_audit shape (camelCase).
const mapRow = (over: Record<string, unknown> = {}) => ({
  name: "prop_x",
  resource: "map-a",
  files: ["map-a/stream/prop_x.ydr", "map-a/stream/prop_x.ytd"],
  ytdBytes: 90,
  triangles: { high: 10, medium: 5, low: 2, veryLow: 1 },
  problems: [],
  ...over,
});

// vehicle_audit shape (snake_case, no files list).
const vehicleRow = (over: Record<string, unknown> = {}) => ({
  name: "adder",
  resource: "cars",
  ytd_bytes: 90,
  triangles: { high: 10, medium: 5, low: 2, very_low: 1 },
  problems: [],
  ...over,
});

describe("auditRows", () => {
  test("reads both report shapes", () => {
    expect(auditRows({ models: [mapRow()] }).length).toBe(1);
    expect(auditRows({ vehicles: [vehicleRow()] }).length).toBe(1);
    expect(auditRows({ totals: {} })).toEqual([]);
    expect(auditRows(null)).toEqual([]);
  });
});

describe("evaluateBudgets", () => {
  test("a ytd at the budget passes, over it fails", () => {
    expect(evaluateBudgets([mapRow({ ytdBytes: 100 })], budgets)).toEqual([]);
    const v = evaluateBudgets([mapRow({ ytdBytes: 101 })], budgets);
    expect(v.map((x) => x.rule)).toEqual(["ytd-over-budget"]);
  });

  test("missing LODs fail only above the triangle threshold", () => {
    const at = mapRow({ triangles: { high: 20, medium: 0, low: 0, veryLow: 0 } });
    const over = mapRow({ triangles: { high: 21, medium: 0, low: 0, veryLow: 0 } });
    const ok = mapRow({ triangles: { high: 21, medium: 1, low: 1, veryLow: 0 } });
    expect(evaluateBudgets([at], budgets)).toEqual([]);
    expect(evaluateBudgets([ok], budgets)).toEqual([]);
    expect(evaluateBudgets([over], budgets)[0].rule).toBe(
      "missing-lods-over-budget",
    );
  });

  test("the vehicle shape is judged by the same numbers", () => {
    const v = evaluateBudgets(
      [vehicleRow({ ytd_bytes: 500 })],
      budgets,
    );
    expect(v[0].rule).toBe("ytd-over-budget");
    expect(v[0].name).toBe("adder");
  });

  test("a corrupt file in a changed row fails", () => {
    const row = mapRow({
      problems: [{ file: "prop_x.ydr", cause: "corrupt", message: "bad deflate" }],
    });
    expect(evaluateBudgets([row], budgets).map((v) => v.rule)).toEqual([
      "damaged",
    ]);
    // Unsupported (Gen9) is not proof of damage and does not fail.
    const gen9 = mapRow({
      problems: [{ file: "prop_x.ydr", cause: "unsupported-format", message: "Gen9" }],
    });
    expect(evaluateBudgets([gen9], budgets)).toEqual([]);
  });
});

describe("gateRows", () => {
  test("null changed judges every row", () => {
    expect(gateRows([mapRow(), vehicleRow()], null).length).toBe(2);
  });

  test("only rows touching a changed file are judged", () => {
    const rows = [mapRow(), mapRow({ name: "other", files: ["b/stream/other.ydr"] })];
    const changed = new Set(["map-a/stream/prop_x.ytd"]);
    const judged = gateRows(rows, changed);
    expect(judged.length).toBe(1);
    expect(judged[0].name).toBe("prop_x");
  });

  test("vehicle rows match a changed file by model stem", () => {
    const changed = new Set(["resources/cars/stream/adder.yft"]);
    expect(gateRows([vehicleRow()], changed).length).toBe(1);
    expect(gateRows([vehicleRow({ name: "sultan" })], changed).length).toBe(0);
  });

  test("backslashes and case do not matter", () => {
    const changed = new Set(["MAP-A\\STREAM\\PROP_X.YDR"]);
    expect(gateRows([mapRow()], changed).length).toBe(1);
  });
});

test("the shipped defaults carry the issue numbers", () => {
  expect(DEFAULT_BUDGETS.maxYtdBytes).toBe(8 * 1024 * 1024);
  expect(DEFAULT_BUDGETS.missingLodTriThreshold).toBe(20_000);
});
