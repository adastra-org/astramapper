// Asset budget gate: fail when a changed streamed asset is over budget.
//
//   bun scripts/asset-budget.ts <audit.json> [more.json ...]
//       [--budgets scripts/asset-budgets.json] [--changed changed.txt]
//
// Audits are the cw-core ones (`vehicle_audit`, `map_model_audit`) — both row
// shapes are read. With `--changed`, only rows touching a changed file are
// judged, which is the CI mode: a PR to the server repo fails only for what
// it adds, not for the backlog already there. Without it every row is judged
// (the local full-audit mode). Exit 1 with one line per violation, 0 when
// clean. Budgets live in asset-budgets.json next to this script; the numbers
// there are the starting ones from the issues (8 MiB per `.ytd`, missing LODs
// over 20k high triangles) and are meant to be retuned from audit output.

import { readFileSync } from "node:fs";
import { join } from "node:path";

export type Budgets = {
  /** Per-model `.ytd` bytes over this fail. */
  maxYtdBytes: number;
  /** High triangles over this with no medium or low LOD fail. */
  missingLodTriThreshold: number;
};

export const DEFAULT_BUDGETS: Budgets = {
  maxYtdBytes: 8 * 1024 * 1024,
  missingLodTriThreshold: 20_000,
};

export type Violation = { name: string; rule: string; detail: string };

type Row = Record<string, unknown>;

function num(row: Row, camel: string, snake: string): number {
  const v = row[camel] ?? row[snake];
  return typeof v === "number" ? v : 0;
}

function triangles(row: Row): { high: number; medium: number; low: number } {
  const t = (row.triangles ?? {}) as Row;
  return {
    high: num(t, "high", "high"),
    medium: num(t, "medium", "medium"),
    low: num(t, "low", "low"),
  };
}

/** Every path a row can be matched against a changed-file list by. */
export function rowPaths(row: Row): string[] {
  const files = row.files;
  if (Array.isArray(files) && files.every((f) => typeof f === "string")) {
    return files as string[];
  }
  const name = typeof row.name === "string" ? row.name : "";
  return name ? [name] : [];
}

function normalizePath(p: string): string {
  return p.replace(/\\/g, "/").toLowerCase();
}

function stem(p: string): string {
  const base = normalizePath(p).split("/").pop() ?? p;
  return base.replace(/\.(ydr|ydd|yft|ytd|ybn|ymap)$/, "");
}

/**
 * Audit rows out of either report shape: `models` (map_model_audit) or
 * `vehicles` (vehicle_audit). Unknown shapes yield no rows.
 */
export function auditRows(report: unknown): Row[] {
  if (typeof report !== "object" || report === null) return [];
  const r = report as Row;
  for (const key of ["models", "vehicles"]) {
    const rows = r[key];
    if (Array.isArray(rows)) return rows as Row[];
  }
  return [];
}

/** Rows in the audit that touch one of `changed` (null changed = all rows). */
export function gateRows(rows: Row[], changed: Set<string> | null): Row[] {
  if (changed === null) return rows;
  const stems = new Set([...changed].map(stem));
  return rows.filter((row) =>
    rowPaths(row).some((p) => {
      const n = normalizePath(p);
      return changed.has(n) || [...changed].some((c) => n.endsWith(c) || c.endsWith(n)) || stems.has(stem(p));
    }),
  );
}

export function evaluateBudgets(rows: Row[], budgets: Budgets): Violation[] {
  const out: Violation[] = [];
  for (const row of rows) {
    const name = typeof row.name === "string" ? row.name : "(unnamed)";
    const ytdBytes = num(row, "ytdBytes", "ytd_bytes");
    if (ytdBytes > budgets.maxYtdBytes) {
      out.push({
        name,
        rule: "ytd-over-budget",
        detail: `.ytd bytes ${ytdBytes} > budget ${budgets.maxYtdBytes}`,
      });
    }
    const tris = triangles(row);
    if (
      tris.high > budgets.missingLodTriThreshold &&
      (tris.medium === 0 || tris.low === 0)
    ) {
      out.push({
        name,
        rule: "missing-lods-over-budget",
        detail: `high triangles ${tris.high} > ${budgets.missingLodTriThreshold} with medium ${tris.medium}, low ${tris.low}`,
      });
    }
    const problems = row.problems;
    if (Array.isArray(problems)) {
      for (const p of problems as Row[]) {
        if (p.cause === "corrupt") {
          out.push({
            name,
            rule: "damaged",
            detail: `${String(p.file ?? "?")}: ${String(p.message ?? "")}`,
          });
        }
      }
    }
  }
  return out;
}

function readBudgets(path: string | undefined): Budgets {
  if (!path) return DEFAULT_BUDGETS;
  const parsed = JSON.parse(readFileSync(path, "utf8")) as Partial<Budgets>;
  return { ...DEFAULT_BUDGETS, ...parsed };
}

function main(argv: string[]): number {
  const audits: string[] = [];
  let budgetsPath: string | undefined;
  let changedPath: string | undefined;
  for (let i = 0; i < argv.length; i++) {
    const a = argv[i];
    if (a === "--budgets") budgetsPath = argv[++i];
    else if (a === "--changed") changedPath = argv[++i];
    else if (a.startsWith("--")) throw new Error(`unknown argument ${a}`);
    else audits.push(a);
  }
  if (audits.length === 0) {
    console.error(
      "usage: bun scripts/asset-budget.ts <audit.json> [...] [--budgets file] [--changed file]",
    );
    return 2;
  }
  const budgets = readBudgets(
    budgetsPath ?? join(import.meta.dir, "asset-budgets.json"),
  );
  const changed = changedPath
    ? new Set(
        readFileSync(changedPath, "utf8")
          .split(/\r?\n/)
          .map((l) => normalizePath(l.trim()))
          .filter((l) => l && !l.startsWith("#")),
      )
    : null;

  const rows: Row[] = [];
  for (const audit of audits) {
    rows.push(...auditRows(JSON.parse(readFileSync(audit, "utf8"))));
  }
  const judged = gateRows(rows, changed);
  const violations = evaluateBudgets(judged, budgets);
  if (changed) {
    console.log(
      `asset-budget: ${judged.length} changed row(s) judged against ${audits.length} audit(s)`,
    );
  }
  for (const v of violations) {
    console.log(`FAIL ${v.name} ${v.rule}: ${v.detail}`);
  }
  if (violations.length > 0) {
    console.log(`asset-budget: ${violations.length} violation(s)`);
    return 1;
  }
  console.log("asset-budget: ok");
  return 0;
}

if (import.meta.main) {
  process.exit(main(process.argv.slice(2)));
}
