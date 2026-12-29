import type * as vscodeType from "vscode";
import type { BranchRecord, PgarborCli } from "./pgarborCli";

export interface BranchTreeNode {
  readonly key: string;
  readonly branch: BranchRecord;
  readonly children: readonly BranchTreeNode[];
  readonly depth: number;
  readonly isActive: boolean;
  readonly isOrphan: boolean;
  readonly inCycle: boolean;
}

export interface BuildBranchTreeOptions {
  readonly activeBranch?: string | null;
  readonly includeDeleted?: boolean;
}

export interface BranchNodeDisplay {
  readonly label: string;
  readonly description: string;
  readonly tooltip: string;
  readonly contextValue: string;
  readonly iconId: string;
}

function compareBranches(a: BranchRecord, b: BranchRecord, activeBranch: string | null): number {
  if (a.isDefault !== b.isDefault) {
    return a.isDefault ? -1 : 1;
  }
  const aActive = activeBranch !== null && a.name === activeBranch;
  const bActive = activeBranch !== null && b.name === activeBranch;
  if (aActive !== bActive) {
    return aActive ? -1 : 1;
  }
  return a.name.localeCompare(b.name);
}

export function formatBytes(bytes: number): string {
  if (!Number.isFinite(bytes) || bytes < 0) {
    return "0 B";
  }
  if (bytes < 1024) {
    return `${Math.round(bytes)} B`;
  }
  const units = ["KiB", "MiB", "GiB", "TiB"];
  let value = bytes / 1024;
  let unitIndex = 0;
  while (value >= 1024 && unitIndex < units.length - 1) {
    value /= 1024;
    unitIndex += 1;
  }
  return `${value >= 10 ? value.toFixed(0) : value.toFixed(1)} ${units[unitIndex]}`;
}

export function buildBranchTree(
  branches: readonly BranchRecord[],
  options: BuildBranchTreeOptions = {}
): BranchTreeNode[] {
  const activeBranch = options.activeBranch ?? null;
  const includeDeleted = options.includeDeleted === true;

  const filtered = branches.filter((branch) => includeDeleted || branch.state !== "deleted");

  // Map by branch name (parent links reference branch names); keep duplicates visible as orphans.
  const byName = new Map<string, BranchRecord>();
  const duplicates: BranchRecord[] = [];
  for (const branch of filtered) {
    if (!byName.has(branch.name)) {
      byName.set(branch.name, branch);
    } else {
      duplicates.push(branch);
    }
  }

  const childrenMap = new Map<string, BranchRecord[]>();
  const roots: BranchRecord[] = [];
  const orphanNames = new Set<string>();

  for (const branch of byName.values()) {
    if (branch.parent === null || branch.parent === "") {
      roots.push(branch);
    } else if (branch.parent === branch.name || !byName.has(branch.parent)) {
      if (branch.parent !== branch.name) {
        orphanNames.add(branch.name);
      }
      roots.push(branch);
    } else {
      const list = childrenMap.get(branch.parent);
      if (list) {
        list.push(branch);
      } else {
        childrenMap.set(branch.parent, [branch]);
      }
    }
  }

  const cycleNames = new Set<string>();
  const placed = new Set<string>();

  // Detect cycles across all nodes before placing roots so every component appears once.
  const visitState = new Map<string, 1 | 2>();
  const stack: string[] = [];

  for (const start of byName.values()) {
    if (start.parent === start.name) {
      cycleNames.add(start.name);
    }
    if (visitState.has(start.name)) {
      continue;
    }
    let current: string | null = start.name;
    stack.length = 0;
    const stackIndex = new Map<string, number>();
    while (current !== null && byName.has(current)) {
      const state = visitState.get(current);
      if (state === 2) {
        break;
      }
      if (state === 1) {
        const idx = stackIndex.get(current) ?? 0;
        for (let i = idx; i < stack.length; i += 1) {
          cycleNames.add(stack[i]);
        }
        break;
      }
      visitState.set(current, 1);
      stackIndex.set(current, stack.length);
      stack.push(current);
      const record = byName.get(current);
      const next = record?.parent ?? null;
      current = next && next !== "" ? next : null;
    }
    for (const visitedName of stack) {
      visitState.set(visitedName, 2);
    }
  }

  const buildNode = (
    branch: BranchRecord,
    depth: number,
    ancestors: Set<string>,
    isOrphan: boolean,
    keySuffix = ""
  ): BranchTreeNode => {
    placed.add(branch.name);
    const nextAncestors = new Set(ancestors);
    nextAncestors.add(branch.name);

    const rawChildren = childrenMap.get(branch.name) ?? [];
    rawChildren.sort((a, b) => compareBranches(a, b, activeBranch));
    const children: BranchTreeNode[] = [];
    for (const child of rawChildren) {
      if (nextAncestors.has(child.name) || placed.has(child.name)) {
        continue;
      }
      children.push(buildNode(child, depth + 1, nextAncestors, false));
    }

    return {
      key: `${branch.id || branch.name}${keySuffix}`,
      branch,
      children,
      depth,
      isActive: activeBranch !== null && branch.name === activeBranch,
      isOrphan,
      inCycle: cycleNames.has(branch.name)
    };
  };

  roots.sort((a, b) => compareBranches(a, b, activeBranch));
  const result: BranchTreeNode[] = [];
  for (const root of roots) {
    if (!placed.has(root.name)) {
      result.push(buildNode(root, 0, new Set(), orphanNames.has(root.name)));
    }
  }

  // Promote one deterministic representative from each remaining unplaced cycle component.
  const remaining = [...byName.values()]
    .filter((branch) => !placed.has(branch.name))
    .sort((a, b) => compareBranches(a, b, activeBranch));
  for (const branch of remaining) {
    if (!placed.has(branch.name)) {
      result.push(buildNode(branch, 0, new Set(), false));
    }
  }

  duplicates.sort((a, b) => compareBranches(a, b, activeBranch));
  for (let i = 0; i < duplicates.length; i += 1) {
    const dup = duplicates[i];
    result.push({
      key: `${dup.id || dup.name}#dup-${i}`,
      branch: dup,
      children: [],
      depth: 0,
      isActive: activeBranch !== null && dup.name === activeBranch,
      isOrphan: dup.parent !== null && !byName.has(dup.parent),
      inCycle: false
    });
  }

  return result;
}

export function formatBranchNodeDisplay(node: BranchTreeNode): BranchNodeDisplay {
  const { branch, isActive, isOrphan, inCycle } = node;
  const label = `${isActive ? "● " : ""}${branch.name}${branch.isDefault ? " *" : ""}`;

  const descParts: string[] = [];
  if (isActive) {
    descParts.push("active");
  }
  if (branch.isProtected) {
    descParts.push("protected");
  }
  if (branch.state === "deleted") {
    descParts.push("deleted");
  }
  if (isOrphan) {
    descParts.push("orphan");
  }
  if (inCycle) {
    descParts.push("cycle");
  }
  descParts.push(`seq ${branch.headSeq}`);
  if (branch.space) {
    descParts.push(formatBytes(branch.space.exclusiveBytes));
  }
  if (branch.served) {
    descParts.push("served");
  }

  const tooltipLines = [
    `Branch: ${branch.name}${branch.isDefault ? " (default)" : ""}`,
    `Head seq: ${branch.headSeq}`,
    `State: ${branch.state}`
  ];
  if (branch.parent) {
    tooltipLines.push(`Parent: ${branch.parent}${isOrphan ? " (missing)" : ""}`);
  }
  if (branch.isProtected) {
    tooltipLines.push("Protected: yes");
  }
  if (isActive) {
    tooltipLines.push("Active handle: .pgabranch");
  }
  if (inCycle) {
    tooltipLines.push("Warning: cycle detected in branch parent metadata");
  }
  if (branch.snapshots.length > 0) {
    tooltipLines.push(`Snapshots: ${branch.snapshots.join(", ")}`);
  }
  if (branch.space) {
    tooltipLines.push(
      `Space: ${formatBytes(branch.space.exclusiveBytes)} exclusive / ${formatBytes(branch.space.bytes)} retained`
    );
  }

  let contextValue = "pgarbor.branch";
  if (branch.state === "deleted") {
    contextValue = "pgarbor.branch.deleted";
  } else if (branch.isDefault && branch.isProtected) {
    contextValue = "pgarbor.branch.default.protected";
  } else if (branch.isDefault) {
    contextValue = "pgarbor.branch.default";
  } else if (branch.isProtected) {
    contextValue = "pgarbor.branch.protected";
  }

  let iconId = "git-branch";
  if (branch.state === "deleted") {
    iconId = "trash";
  } else if (branch.isProtected) {
    iconId = "shield";
  } else if (branch.isDefault) {
    iconId = "star-full";
  } else if (isActive) {
    iconId = "check";
  }

  return {
    label,
    description: descParts.join(" · "),
    tooltip: tooltipLines.join("\n"),
    contextValue,
    iconId
  };
}

export interface BranchTreeProviderDeps {
  readonly cli: PgarborCli;
  readonly getDbPath: () => Promise<string | null>;
  readonly getActiveBranch: () => string | null;
  readonly onBranchesLoaded?: (branches: readonly BranchRecord[], dbPath: string) => void;
  readonly onError?: (error: unknown) => void;
}

export interface BranchTreeController {
  readonly provider: vscodeType.TreeDataProvider<BranchTreeNode>;
  refresh(): void;
  getCachedBranches(): readonly BranchRecord[];
  dispose(): void;
}

export function createBranchTreeProvider(
  vscode: typeof vscodeType,
  deps: BranchTreeProviderDeps
): BranchTreeController {
  const emitter = new vscode.EventEmitter<BranchTreeNode | undefined | null | void>();
  let cachedBranches: readonly BranchRecord[] = [];
  let cachedRoots: BranchTreeNode[] = [];

  const provider: vscodeType.TreeDataProvider<BranchTreeNode> = {
    onDidChangeTreeData: emitter.event,
    getTreeItem(element: BranchTreeNode): vscodeType.TreeItem {
      const display = formatBranchNodeDisplay(element);
      const collapsible =
        element.children.length > 0 ? 2 /* Expanded */ : 0 /* None */;
      const item = new vscode.TreeItem(display.label, collapsible);
      item.id = element.key;
      item.description = display.description;
      item.tooltip = display.tooltip;
      item.contextValue = display.contextValue;
      item.iconPath = new vscode.ThemeIcon(display.iconId);
      return item;
    },
    async getChildren(element?: BranchTreeNode): Promise<BranchTreeNode[]> {
      if (element) {
        return [...element.children];
      }
      const dbPath = await deps.getDbPath();
      if (!dbPath) {
        cachedBranches = [];
        cachedRoots = [];
        return [];
      }
      try {
        const report = await deps.cli.branchList(dbPath, { space: true });
        cachedBranches = report.branches;
        cachedRoots = buildBranchTree(report.branches, {
          activeBranch: deps.getActiveBranch()
        });
        deps.onBranchesLoaded?.(report.branches, dbPath);
        return cachedRoots;
      } catch (error) {
        cachedBranches = [];
        cachedRoots = [];
        deps.onError?.(error);
        return [];
      }
    }
  };

  return {
    provider,
    refresh(): void {
      emitter.fire();
    },
    getCachedBranches(): readonly BranchRecord[] {
      return cachedBranches;
    },
    dispose(): void {
      emitter.dispose();
    }
  };
}
