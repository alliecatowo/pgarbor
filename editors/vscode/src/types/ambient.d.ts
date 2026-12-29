// Minimal ambient declarations so `editors/vscode` compiles with zero npm dependencies.

declare var process: {
  readonly env: Record<string, string | undefined>;
  readonly platform: string;
  cwd(): string;
};

declare var require: (id: string) => unknown;
declare function setTimeout(callback: () => void, ms: number): unknown;
declare function clearTimeout(timer: unknown): void;

declare module "node:child_process" {
  export interface ExecFileOptions {
    cwd?: string;
    env?: Record<string, string | undefined>;
    encoding?: "utf8";
    timeout?: number;
    maxBuffer?: number;
    shell?: false;
    windowsHide?: boolean;
  }

  export interface ExecFileError extends Error {
    code?: number | string;
    signal?: string | null;
    killed?: boolean;
  }

  export interface ChildProcessLike {
    readonly stdin: {
      write(data: string): void;
      end(): void;
      on(event: "error", listener: (err: Error) => void): void;
    } | null;
    readonly stdout: {
      setEncoding(encoding: "utf8"): void;
      on(event: "data", listener: (chunk: string) => void): void;
    } | null;
    readonly stderr: {
      setEncoding(encoding: "utf8"): void;
      on(event: "data", listener: (chunk: string) => void): void;
    } | null;
    on(event: "error", listener: (err: ExecFileError) => void): void;
    on(event: "close", listener: (code: number | null, signal: string | null) => void): void;
    kill(): boolean;
  }

  export interface SpawnOptions {
    cwd?: string;
    env?: Record<string, string | undefined>;
    shell?: false;
    windowsHide?: boolean;
    stdio?: ["pipe", "pipe", "pipe"];
  }

  export function spawn(
    command: string,
    args: readonly string[],
    options?: SpawnOptions
  ): ChildProcessLike;

  export function execFile(
    file: string,
    args: readonly string[],
    options: ExecFileOptions,
    callback: (error: ExecFileError | null, stdout: string, stderr: string) => void
  ): unknown;
}

declare module "node:fs" {
  export interface Dirent {
    readonly name: string;
    isDirectory(): boolean;
    isFile(): boolean;
  }

  export function readFileSync(path: string, encoding: "utf8"): string;
  export function writeFileSync(path: string, data: string, encoding: "utf8"): void;
  export function mkdtempSync(prefix: string): string;
  export function rmSync(path: string, options?: { recursive?: boolean; force?: boolean }): void;
  export function existsSync(path: string): boolean;
  export function readdirSync(path: string, options: { withFileTypes: true }): Dirent[];
}

declare module "node:os" {
  export function tmpdir(): string;
}

declare module "node:path" {
  export function dirname(p: string): string;
  export function basename(p: string): string;
  export function isAbsolute(p: string): boolean;
  export function join(...paths: string[]): string;
  export function resolve(...paths: string[]): string;
  export function relative(from: string, to: string): string;
}

declare module "node:url" {
  export class URLSearchParams {
    constructor(init?: string | Record<string, string>);
    get(name: string): string | null;
    set(name: string, value: string): void;
    toString(): string;
  }
}

declare module "vscode" {
  export interface Disposable {
    dispose(): unknown;
  }

  export interface Event<T> {
    (listener: (e: T) => unknown, thisArgs?: unknown, disposables?: Disposable[]): Disposable;
  }

  export class EventEmitter<T> implements Disposable {
    readonly event: Event<T>;
    fire(data: T): void;
    dispose(): void;
  }

  export interface Uri {
    readonly scheme: string;
    readonly authority: string;
    readonly path: string;
    readonly query: string;
    readonly fragment: string;
    readonly fsPath: string;
    toString(skipEncoding?: boolean): string;
    with(change: { scheme?: string; authority?: string; path?: string; query?: string; fragment?: string }): Uri;
  }

  export namespace Uri {
    export function file(path: string): Uri;
    export function parse(value: string, strict?: boolean): Uri;
    export function from(components: {
      scheme: string;
      authority?: string;
      path?: string;
      query?: string;
      fragment?: string;
    }): Uri;
  }

  export class Position {
    readonly line: number;
    readonly character: number;
    constructor(line: number, character: number);
  }

  export class Range {
    readonly start: Position;
    readonly end: Position;
    constructor(startLine: number, startCharacter: number, endLine: number, endCharacter: number);
    constructor(start: Position, end: Position);
  }

  export class Selection extends Range {
    readonly isEmpty: boolean;
  }

  export interface Command {
    title: string;
    command: string;
    tooltip?: string;
    arguments?: unknown[];
  }

  export class CodeLens {
    readonly range: Range;
    command?: Command;
    readonly isResolved: boolean;
    constructor(range: Range, command?: Command);
  }

  export class ThemeIcon {
    readonly id: string;
    readonly color?: ThemeColor;
    constructor(id: string, color?: ThemeColor);
  }

  export class ThemeColor {
    readonly id: string;
    constructor(id: string);
  }

  export const enum TreeItemCollapsibleState {
    None = 0,
    Collapsed = 1,
    Expanded = 2
  }

  export class TreeItem {
    label?: string;
    id?: string;
    iconPath?: ThemeIcon;
    description?: string | boolean;
    tooltip?: string;
    command?: Command;
    contextValue?: string;
    collapsibleState?: TreeItemCollapsibleState;
    constructor(label: string, collapsibleState?: TreeItemCollapsibleState);
  }

  export interface TreeDataProvider<T> {
    readonly onDidChangeTreeData?: Event<T | undefined | null | void>;
    getTreeItem(element: T): TreeItem;
    getChildren(element?: T): T[] | Promise<T[]>;
  }

  export interface TextDocumentContentProvider {
    readonly onDidChange?: Event<Uri>;
    provideTextDocumentContent(uri: Uri, token?: CancellationToken): string | Promise<string>;
  }

  export interface CodeLensProvider<T extends CodeLens = CodeLens> {
    readonly onDidChangeCodeLenses?: Event<void>;
    provideCodeLenses(document: TextDocument, token?: CancellationToken): T[] | Promise<T[]>;
  }

  export interface CancellationToken {
    readonly isCancellationRequested: boolean;
  }

  export interface TextDocument {
    readonly uri: Uri;
    readonly languageId: string;
    readonly isUntitled: boolean;
    readonly isDirty: boolean;
    readonly lineCount: number;
    getText(range?: Range): string;
    save(): Promise<boolean>;
  }

  export interface TextEditor {
    readonly document: TextDocument;
    readonly selection: Selection;
  }

  export interface QuickPickItem {
    label: string;
    description?: string;
    detail?: string;
    picked?: boolean;
  }

  export interface QuickPickOptions {
    placeHolder?: string;
    title?: string;
    matchOnDescription?: boolean;
    matchOnDetail?: boolean;
  }

  export interface InputBoxOptions {
    prompt?: string;
    placeHolder?: string;
    title?: string;
    value?: string;
    validateInput?(value: string): string | undefined;
  }

  export interface MessageOptions {
    modal?: boolean;
    detail?: string;
  }

  export const enum StatusBarAlignment {
    Left = 1,
    Right = 2
  }

  export interface StatusBarItem extends Disposable {
    text: string;
    tooltip?: string;
    color?: string | ThemeColor;
    backgroundColor?: ThemeColor;
    command?: string | Command;
    show(): void;
    hide(): void;
  }

  export interface OutputChannel extends Disposable {
    append(value: string): void;
    appendLine(value: string): void;
    clear(): void;
    show(preserveFocus?: boolean): void;
  }

  export interface Webview {
    html: string;
  }

  export interface WebviewPanel extends Disposable {
    readonly webview: Webview;
    title: string;
    reveal(viewColumn?: ViewColumn): void;
    onDidDispose(listener: () => unknown): Disposable;
  }

  export const enum ViewColumn {
    Active = -1,
    Beside = -2,
    One = 1,
    Two = 2
  }

  export interface FileSystemWatcher extends Disposable {
    onDidCreate(listener: (uri: Uri) => unknown): Disposable;
    onDidChange(listener: (uri: Uri) => unknown): Disposable;
    onDidDelete(listener: (uri: Uri) => unknown): Disposable;
  }

  export interface WorkspaceFolder {
    readonly uri: Uri;
    readonly name: string;
    readonly index: number;
  }

  export interface WorkspaceConfiguration {
    get<T>(section: string): T | undefined;
    get<T>(section: string, defaultValue: T): T;
  }

  export interface ConfigurationChangeEvent {
    affectsConfiguration(section: string): boolean;
  }

  export interface ExtensionContext {
    readonly subscriptions: Disposable[];
  }

  export namespace env {
    export const clipboard: {
      writeText(value: string): Promise<void>;
    };
  }

  export namespace commands {
    export function registerCommand(command: string, callback: (...args: unknown[]) => unknown): Disposable;
    export function executeCommand<T = unknown>(command: string, ...rest: unknown[]): Promise<T>;
  }

  export namespace languages {
    export function registerCodeLensProvider(
      selector: { language?: string; scheme?: string },
      provider: CodeLensProvider
    ): Disposable;
    export function setTextDocumentLanguage(document: TextDocument, languageId: string): Promise<TextDocument>;
  }

  export namespace workspace {
    export const workspaceFolders: readonly WorkspaceFolder[] | undefined;
    export const textDocuments: readonly TextDocument[];
    export function getConfiguration(section?: string): WorkspaceConfiguration;
    export function onDidChangeConfiguration(listener: (e: ConfigurationChangeEvent) => unknown): Disposable;
    export function registerTextDocumentContentProvider(
      scheme: string,
      provider: TextDocumentContentProvider
    ): Disposable;
    export function openTextDocument(uriOrOptions: Uri | { content?: string; language?: string }): Promise<TextDocument>;
    export function createFileSystemWatcher(globPattern: string): FileSystemWatcher;
    export function findFiles(include: string, exclude?: string, maxResults?: number): Promise<Uri[]>;
  }

  export namespace window {
    export const activeTextEditor: TextEditor | undefined;
    export function createTreeView<T>(
      viewId: string,
      options: { treeDataProvider: TreeDataProvider<T>; showCollapseAll?: boolean }
    ): Disposable;
    export function createStatusBarItem(alignment?: StatusBarAlignment, priority?: number): StatusBarItem;
    export function createOutputChannel(name: string): OutputChannel;
    export function createWebviewPanel(
      viewType: string,
      title: string,
      showOptions: ViewColumn,
      options?: { enableScripts?: boolean }
    ): WebviewPanel;
    export function showTextDocument(
      document: TextDocument,
      options?: { preview?: boolean; viewColumn?: ViewColumn }
    ): Promise<TextEditor>;
    export function showInputBox(options?: InputBoxOptions): Promise<string | undefined>;
    export function showQuickPick<T extends QuickPickItem>(
      items: readonly T[],
      options?: QuickPickOptions
    ): Promise<T | undefined>;
    export function showInformationMessage(
      message: string,
      ...items: string[]
    ): Promise<string | undefined>;
    export function showWarningMessage(
      message: string,
      options: MessageOptions,
      ...items: string[]
    ): Promise<string | undefined>;
    export function showErrorMessage(message: string): Promise<string | undefined>;
  }
}
