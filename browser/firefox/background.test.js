"use strict";

const assert = require("node:assert/strict");
const {test} = require("node:test");
const {runInNewContext} = require("node:vm");
const {createBridge, sameResource} = require("./background.js");

const job = {
  id: "a".repeat(32),
  topic: "https://example.test/forum?id=42",
  attachment: "https://example.test/download?id=42",
  topic_parameter: "id",
  expires_at: 3600,
};
const tab = {id: 1, url: job.topic + "#reply"};
const otherJob = {
  ...job,
  id: "b".repeat(32),
  topic: "https://example.test/forum?id=43",
  attachment: "https://example.test/download?id=43",
  torrent_saved: true,
  page_selector: "article",
};
const otherTab = {id: 2, url: otherJob.topic};

function fixture() {
  const calls = {native: [], downloads: [], clipboard: [], badges: []};
  const response = {ready: false, item: undefined, torrentSaved: false, pages: new Map()};
  const removed = [];
  const memory = new Map();
  const api = {
    browserAction: {
      setBadgeText: async ({text}) => calls.badges.push(text),
      setTitle: async () => {},
    },
    storage: {local: {
      get: async key => key === null
        ? structuredClone(Object.fromEntries(memory))
        : {[key]: structuredClone(memory.get(key))},
      set: async values => {
        for (const [key, value] of Object.entries(values)) memory.set(key, structuredClone(value));
      },
      remove: async key => memory.delete(key),
    }},
    tabs: {executeScript: async (id, {code}) => [runInNewContext(code, {
      URL,
      location: {href: response.pages.get(id) || response.page || tab.url},
      document: {
        querySelector: selector => selector === "article" && response.pages.get(id) === otherJob.topic
          ? {getClientRects: () => [{}]} : null,
        links: response.ready ? [{
          href: response.link || job.attachment,
          getClientRects: () => [{}],
        }] : [],
        documentElement: {
          cloneNode: () => ({
            outerHTML: "<html><img src='cover.jpg'></html>",
            querySelectorAll: selector => selector.includes("script")
              ? [{remove: () => removed.push(selector)}] : [],
          }),
        },
      },
    })]},
    downloads: {
      download: async config => {
        calls.downloads.push(config);
        response.item ??= {state: "in_progress", url: job.attachment, exists: true};
        return 17;
      },
      search: async () => response.item ? [response.item] : [],
    },
    runtime: {sendNativeMessage: async (target, message) => {
      assert.equal(target, "org.archivesift.firefox");
      calls.native.push(message);
      if (message.type === "offer") {
        return {type: "job", job: message.topic === otherJob.topic
          ? otherJob : {...job, torrent_saved: response.torrentSaved}};
      }
      if (message.type === "complete") return {type: "imported"};
      if (message.id === job.id && response.holdPage) await response.holdPage;
      return {type: "page_imported", images: 1, incomplete: false};
    }},
  };
  return {bridge: createBridge(api, text => calls.clipboard.push(text), () => 1000), calls, response, removed, memory};
}

test("matches only the expected origin, path and unique topic parameter", () => {
  assert.ok(sameResource(job.topic + "&tracking=0#reply", job.topic, "id"));
  for (const url of [
    "https://evil.example.test/forum?id=42",
    "https://user@example.test/forum?id=42",
    "https://example.test/forum?id=42&id=22",
    "https://example.test/forum?id=24",
    "https://example.test/download?id=42",
  ]) {
    assert.equal(sameResource(url, job.topic, "id"), false);
  }
});

test("button offers and copies the topic, waits for its link and autoimports once", async () => {
  const {bridge, calls, response, removed} = fixture();
  await bridge.click(tab);
  assert.deepEqual(calls.native, [{type: "offer", topic: tab.url, capture_page: true}]);
  assert.deepEqual(calls.clipboard, [job.topic]);
  assert.equal(calls.downloads.length, 0);
  assert.equal(calls.badges.at(-1), "WAIT");

  response.ready = true;
  response.page = "https://example.test/verification";
  await bridge.resume();
  assert.equal(calls.downloads.length, 0);
  response.page = job.topic;
  response.link = "https://example.test/download?id=99";
  await bridge.resume();
  assert.equal(calls.downloads.length, 0);
  response.link = job.attachment;
  await bridge.resume();
  await bridge.resume();
  assert.equal(calls.downloads.length, 1);
  assert.equal(calls.downloads[0].filename, "ArchiveSift/" + job.id + "/download.torrent");
  assert.equal(calls.downloads[0].url, job.attachment);
  assert.equal(calls.native.length, 1);

  response.item.state = "complete";
  response.item.filename = "C:/Downloads/ArchiveSift/" + job.id + "/download.torrent";
  await bridge.resume();
  await bridge.resume();
  assert.deepEqual(calls.native[1], {
    type: "complete", id: job.id, attachment: job.attachment, filename: response.item.filename,
  });
  assert.deepEqual(calls.native[2], {
    type: "page", id: job.id, html: "<html><img src='cover.jpg'></html>",
  });
  assert.equal(calls.native.length, 3);
  assert.equal(removed.length, 1);
  assert.equal(calls.badges.at(-1), "OK");
});

test("a previously imported torrent gets its images without another download", async () => {
  const {bridge, calls, response} = fixture();
  response.torrentSaved = true;
  response.ready = true;
  await bridge.click(tab);
  assert.equal(calls.downloads.length, 0);
  assert.deepEqual(calls.native.map(message => message.type), ["offer", "page"]);
  assert.equal(calls.badges.at(-1), "OK");
});

test("a browser download for another topic does not get imported", async () => {
  const {bridge, calls, response} = fixture();
  response.ready = true;
  response.item = {
    state: "complete",
    url: "https://example.test/download?id=99",
    exists: true,
    filename: "/tmp/other.torrent",
  };
  await bridge.click(tab);
  assert.equal(calls.native.length, 1);
  assert.equal(calls.badges.at(-1), "ERR");
});

test("a pending older topic cannot block images for a saved torrent in another tab", async () => {
  const {bridge, calls, response, memory} = fixture();
  memory.set("torrentTransfer", {job, tabId: tab.id});
  await bridge.resume();
  assert.equal(calls.badges.at(-1), "WAIT");
  assert.equal(memory.has("torrentTransfer"), false);
  response.pages.set(otherTab.id, otherTab.url);
  await bridge.click(otherTab);
  assert.deepEqual(calls.native.map(message => message.type), ["offer", "page"]);
  assert.equal(calls.native[0].topic, otherJob.topic);
  assert.equal(calls.native[1].id, otherJob.id);
  assert.equal(calls.downloads.length, 0);
  assert.equal(calls.badges.at(-1), "OK");
});

test("a native image import in progress does not consume a click in another tab", async () => {
  const {bridge, calls, response} = fixture();
  response.ready = true;
  response.torrentSaved = true;
  let finish;
  response.holdPage = new Promise(resolve => { finish = resolve; });
  const first = bridge.click(tab);
  await new Promise(resolve => setImmediate(resolve));
  assert.deepEqual(calls.native.map(message => message.type), ["offer", "page"]);
  response.pages.set(otherTab.id, otherTab.url);
  await bridge.click(otherTab);
  assert.equal(calls.native[2].topic, otherJob.topic);
  assert.equal(calls.native[3].id, otherJob.id);
  assert.equal(calls.downloads.length, 0);
  finish();
  await first;
});

test("opening another topic in the same tab still sends the new topic", async () => {
  const {bridge, calls, response} = fixture();
  await bridge.click(tab);
  assert.equal(calls.badges.at(-1), "WAIT");
  response.pages.set(tab.id, otherJob.topic);
  await bridge.click({id: tab.id, url: otherJob.topic});
  await bridge.resume();
  assert.equal(calls.native[1].topic, otherJob.topic);
  assert.equal(calls.native[2].id, otherJob.id);
  assert.equal(calls.badges.at(-1), "OK");
});
