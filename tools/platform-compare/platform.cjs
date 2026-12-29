// 用平台自己的编译器读页面和表的数据流，把它认出的引用写成 JSON，供 compare.py 与图比较。
//
// 平台代码不在本仓库里：--dist 指向本机上一份编译好的平台（含 sys/nodejs/runner.js）。
// 编译器运行时会向服务器要文件和设置，这里用一个只监听本机的小服务从项目目录回答。
//
// 用法：node platform.cjs --dist <平台 dist 目录> --out <文件> 项目名=目录 [项目名=目录...]
//       每行一个文件：{"kind":"page"|"table","file":"/项目名/路径",...}
"use strict";
const fs = require("fs");
const http = require("http");
const path = require("path");

const roots = {};
const options = {};
for (let args = process.argv.slice(2); args.length; ) {
  const word = args.shift();
  if (word.startsWith("--")) options[word.slice(2)] = args.shift();
  else roots[word.slice(0, word.indexOf("="))] = path.resolve(word.slice(word.indexOf("=") + 1));
}
if (!options.dist || !options.out || !Object.keys(roots).length) {
  process.stderr.write("用法：node platform.cjs --dist <目录> --out <文件> 项目名=目录...\n");
  process.exit(2);
}

// ---- 从项目目录回答编译器的请求 ----

const pathOfId = {};
const idOfPath = {};

function onDisk(file) {
  const [, project, rest] = /^\/?([^/]+)\/?(.*)$/.exec(file) || [];
  return project in roots ? path.join(roots[project], rest) : null;
}

function readText(file) {
  return fs.readFileSync(file, "utf8").replace(/^\uFEFF/, "");
}

function fileInfo(file, withContent) {
  if (!file.startsWith("/")) file = "/" + file;
  const local = onDisk(file);
  if (!local || !fs.existsSync(local)) return undefined;
  const folder = fs.statSync(local).isDirectory();
  const id = (idOfPath[file] ??= "ID" + String(Object.keys(idOfPath).length + 1).padStart(20, "0"));
  pathOfId[id] = file;
  const name = path.basename(file);
  return {
    id,
    path: file,
    name,
    type: folder ? "fold" : name.split(".").pop(),
    parentDir: path.dirname(file),
    projectName: file.split("/")[1],
    desc: name.replace(/\.[^.]*$/, ""),
    isFile: !folder,
    isFolder: folder,
    modifyTime: 1,
    createTime: 1,
    permission: {},
    ...(withContent && !folder ? { content: readText(local) } : {}),
  };
}

function absolute(from, link) {
  if (!link || link.startsWith("/")) return link;
  const project = "/" + from.split("/")[1];
  if (link.startsWith("$DATA:")) return project + "/data/tables" + link.slice(6);
  if (link.startsWith("$APP:")) return project + "/app" + link.slice(5);
  if (link.startsWith("$TAPP:")) {
    const app = /^(.*?\.app)(\/|$)/.exec(from);
    return app ? app[1] + link.slice(6) : link;
  }
  return path.posix.join(path.posix.dirname(from), link);
}

/** 服务器发给浏览器的表已把维表路径换成绝对路径。 */
function compiledTable(file, text) {
  try {
    const table = JSON.parse(text);
    for (const field of [...(table.dimensions || []), ...(table.measures || [])]) {
      if (field.dimensionPath) field.dimensionPath = absolute(file, field.dimensionPath);
    }
    return JSON.stringify(table);
  } catch {
    return text;
  }
}

function theme(project, type, name) {
  for (const owner of [project, "sysdata"]) {
    const folder = onDisk(`/${owner}/settings/themes/${type}/${name}`);
    if (!folder || !fs.existsSync(folder)) continue;
    const content = {};
    for (const file of fs.readdirSync(folder).filter((file) => file.endsWith(".json"))) {
      try {
        Object.assign(content, JSON.parse(readText(path.join(folder, file))));
      } catch {
        // 主题只影响外观，读不懂就当没有。
      }
    }
    return { name, type, projectName: owner, content };
  }
  return { name, type, projectName: project, content: {} };
}

function answer(url) {
  let route = decodeURIComponent(url.pathname);
  const id = /\/(ID\d{20})/.exec(route);
  if (id) route = route.replace(id[0], pathOfId[id[1]]);
  let found;
  if ((found = /getFileInfo(\/.*)$/.exec(route)))
    return fileInfo(found[1], url.searchParams.get("downloadContent") === "true");
  if ((found = /(getFileContent|getCompiledInfoContent)(\/.*)$/.exec(route))) {
    const file = found[2].replace("//", "/");
    const info = fileInfo(file, true);
    const compiled = found[1] === "getCompiledInfoContent" && file.endsWith(".tbl");
    return info && (compiled ? compiledTable(file, info.content) : info.content);
  }
  if ((found = /dataRoles\/([^/]+)\/(\w+)/.exec(route)))
    return ["sysdata", found[1]].flatMap((project) => {
      const folder = `/${project}/settings/${found[2]}s`;
      const local = onDisk(folder);
      if (!local || !fs.existsSync(local)) return [];
      const tables = fs.readdirSync(local).filter((file) => file.endsWith(".tbl"));
      return tables.map((file) => fileInfo(`${folder}/${file}`, true));
    });
  if (/download(Sys)?DimData$/.test(route)) {
    const table = url.searchParams.get("dwTablePath");
    const file = table && decodeURIComponent(table);
    return { fields: [], data: [], dwTablePath: file, fileInfo: file && fileInfo(file) };
  }
  if ((found = /getThemeInfo\/([^/]+)\/(\w+)\/(.+)\.json$/.exec(route)))
    return theme(found[1], found[2], found[3]);
  if (route.endsWith("queryThemes")) return { themes: [] };
  if (route.includes("getPublicProjectSettings")) return { data: {} };
  if (/(getInstalled\.json|listTasks|queryLabelLibs)$/.test(route)) return [];
  if (route.endsWith("queryDataSources"))
    return ["defdw", "default"].map((name) => ({
      name,
      enableExtractData: true,
      dbType: "mysql",
      defaultSchema: null,
    }));
  return undefined;
}

const unanswered = new Set();

function serve() {
  const server = http.createServer((request, response) => {
    request.resume();
    request.on("end", () => {
      let body;
      try {
        body = answer(new URL(request.url, "http://localhost"));
      } catch (error) {
        unanswered.add(`${request.url}: ${error.message}`);
      }
      if (body === undefined) {
        unanswered.add(request.url.split("?")[0]);
        response.statusCode = 404;
        body = { message: "not available here" };
      }
      response.setHeader("content-type", "application/json");
      response.end(typeof body === "string" ? body : JSON.stringify(body));
    });
  });
  return new Promise((done) => server.listen(0, "127.0.0.1", () => done(server.address().port)));
}

// ---- 平台的编译器 ----

function platform(port) {
  process.argv = process.argv.slice(0, 2);
  const { log, warn, error } = console;
  require(path.join(path.resolve(options.dist), "sys/nodejs/runner.js"));
  global.SUCC_SERVER_URL = `http://127.0.0.1:${port}`;
  global.ACESSTOKEN = "x";
  global.isLogin = true;
  global.location = { href: "http://127.0.0.1/", search: "", hash: "", pathname: "/", origin: "", host: "" };
  // 编译器对找不到的文件既抛未处理的拒绝，也写控制台；结果里已有同样的信息。
  process.removeAllListeners("unhandledRejection");
  process.on("unhandledRejection", () => {});
  Object.assign(console, { log() {}, warn() {}, error() {} });
  const load = global.requirejsVars.requirejs;
  return {
    load: (names) => new Promise((done, failed) => load(names, (...found) => done(found), failed)),
    restore: () => Object.assign(console, { log, warn, error }),
  };
}

const attempt = (read) => {
  try {
    return read();
  } catch {
    return undefined;
  }
};
const within = (promise, milliseconds) =>
  Promise.race([
    promise,
    new Promise((_, failed) => setTimeout(() => failed(new Error("timeout")), milliseconds)),
  ]);

function pageReader([builder, miniapp, objects, compiler]) {
  // 编译结果只在内部流转，所以在每个 compileProperty 的出口把它记下来。
  let compiled = new Set();
  for (
    let level = compiler.SuperPageCompiler.prototype;
    level && level !== Object.prototype;
    level = Object.getPrototypeOf(level)
  ) {
    if (!Object.prototype.hasOwnProperty.call(level, "compileProperty")) continue;
    const original = level.compileProperty;
    level.compileProperty = function (...args) {
      const result = original.apply(this, args);
      if (result) compiled.add(result);
      return result;
    };
  }
  const kindOf = (item) =>
    item instanceof objects.ModelFieldBuilder
      ? "field"
      : item instanceof objects.ModelBuilder
        ? "model"
        : item instanceof objects.ModelParamBuilder
          ? "modelparam"
          : /Param/.test(item.constructor.name)
            ? "param"
            : "node";
  const describe = (item) => ({
    kind: kindOf(item),
    id: attempt(() => item.getId()),
    type: attempt(() => item.getType()),
  });
  const owners = (item) => {
    const chain = [];
    while (item && chain.length < 12 && !(item instanceof objects.BusinessObjectBuilder)) {
      chain.push({ ...describe(item), class: item.constructor.name });
      const next =
        attempt(() => item.getOwner()) || attempt(() => item.getParent()) || attempt(() => item.owner);
      if (next === item) break;
      item = next;
    }
    return chain;
  };
  return async (file) => {
    compiled = new Set();
    const info = fileInfo(file, true);
    const content = JSON.parse(info.content);
    delete info.content;
    const app = new miniapp.MiniappBuilder();
    app.setInDsn(true);
    const page = new builder.SuperPageBuilder({
      appBuilder: app,
      resid: info.id,
      projectName: info.projectName,
      inDsn: true,
      genCompileInfoInNode: true,
    });
    page.setGenCompiledInfo(true);
    page.setFileInfo(info);
    page.handleModelInitError = () => {};
    await page.loadJSON(content);
    page.compile();
    const text = (exp) => attempt(() => exp.getExp()) || exp.text || exp.exp || exp.source;
    return {
      kind: "page",
      file,
      properties: [...compiled].map((item) => ({
        name: item.n,
        parent: item.pp && item.pp.n,
        expression: item.exp && text(item.exp),
        owners: owners(item.c),
        references: (item.refs || [])
          .filter((reference) => reference.c)
          .map((reference) => ({ property: reference.n, ...describe(reference.c) })),
      })),
    };
  };
}

function tableReader([warehouse]) {
  const column = (field) => {
    const input = attempt(() => field.getInputField());
    const from = input && [
      attempt(() => input.owner.getDataFlowNode().getId()),
      attempt(() => input.getName()),
    ];
    return {
      name: field.getName(),
      stored: attempt(() => field.getDbField()),
      expression: field.fieldInfo && field.fieldInfo.exp,
      references: attempt(() => field.getExpReferFields()),
      from: from && from[1] ? from : undefined,
    };
  };
  return async (file) => {
    const info = fileInfo(file, true);
    const table = new warehouse.DwTableBuilder({ projectName: info.projectName });
    if (table.setFileInfo) table.setFileInfo(info);
    table.fileInfo ||= info;
    table.loadJSON(JSON.parse(info.content), {});
    // 找不到的上游表会一直等下去；已经读到的部分照样可用。
    await within(table.waitReady(), 4000).catch(() => {});
    const flow = table.getDataFlow();
    const nodes = [];
    for (const node of new Set([...Object.values(flow.nodes), flow.getDefaultOutputNode()])) {
      if (!node) continue;
      await within(Promise.resolve(attempt(() => node.getFields())), 4000).catch(() => {});
      const fields = attempt(() => node.getFieldsSync().getFields()) || [];
      nodes.push({
        id: node.getId(),
        type: node.getType(),
        inputs: attempt(() => node.getInputNodes().map((input) => input.getId())) || [],
        columns: fields.map(column),
      });
    }
    return { kind: "table", file, nodes };
  };
}

function* filesOf(project, folder = "") {
  const entries = fs.readdirSync(path.join(roots[project], folder), { withFileTypes: true });
  for (const entry of entries.sort((a, b) => (a.name < b.name ? -1 : 1))) {
    const file = path.posix.join(folder, entry.name);
    if (entry.isDirectory()) yield* filesOf(project, file);
    else yield `/${project}/${file}`;
  }
}

async function main() {
  const tools = platform(await serve());
  const readPage = pageReader(
    await tools.load([
      "app/superpage/superpagebuilder",
      "app/miniapp",
      "metadata/bo/builder",
      "app/superpage/superpagecompiler",
    ]),
  );
  const readTable = tableReader(await tools.load(["dw/dwbuilder"]));
  const out = fs.openSync(options.out, "w");
  const count = { page: 0, table: 0, failed: 0 };
  for (const project of Object.keys(roots)) {
    for (const file of filesOf(project)) {
      let read;
      if (file.endsWith(".spg")) read = readPage;
      else if (file.endsWith(".tbl") && /"dataFlow"\s*:\s*\{/.test(readText(onDisk(file)))) read = readTable;
      else continue;
      let result;
      try {
        result = await read(file);
        count[result.kind] += 1;
      } catch (error) {
        result = { kind: "failed", file, reason: String(error && error.message).slice(0, 300) };
        count.failed += 1;
      }
      fs.writeSync(out, JSON.stringify(result) + "\n");
    }
  }
  tools.restore();
  process.stderr.write(`平台读了 ${count.page} 个页面、${count.table} 个数据流，${count.failed} 个读不了\n`);
  if (options.verbose) process.stderr.write([...unanswered].slice(0, 50).join("\n") + "\n");
  process.exit(0);
}

main().catch((error) => {
  process.stderr.write(String((error && error.stack) || error) + "\n");
  process.exit(1);
});
