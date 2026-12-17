"use strict";

const HOST = "org.archivesift.firefox";
const STORAGE_KEY = "torrentTransfer";

// This function also runs in the clicked tab's isolated extension context.
function sameResource(actual, expected, parameter) {
  try {
    const source = new URL(actual);
    const target = new URL(expected);
    const values = source.searchParams.getAll(parameter);
    return source.origin === target.origin
      && !source.username && !source.password
      && source.pathname === target.pathname
      && values.length === 1 && values[0] === target.searchParams.get(parameter);
  } catch {
    return false;
  }
}

function topicPage(job, matches, capture) {
  if (!matches(location.href, job.topic, job.topic_parameter)) return false;
  const hasDownloadLink = Array.from(document.links).some(link =>
    link.getClientRects().length > 0
    && matches(link.href, job.attachment, job.topic_parameter)
  );
  const post = capture && job.torrent_saved && job.page_selector
    && document.querySelector(job.page_selector);
  const ready = hasDownloadLink || Boolean(post && post.getClientRects().length);
  if (!ready || !capture) return ready;
  const documentCopy = document.documentElement.cloneNode(true);
  const privateNodes = "head > :not(title),script,style,iframe,object,embed,input,textarea,select";
  documentCopy.querySelectorAll(privateNodes).forEach(node => node.remove());
  documentCopy.querySelectorAll("[nonce],[data-csrf-token]").forEach(node => {
    node.removeAttribute("nonce");
    node.removeAttribute("data-csrf-token");
  });
  return documentCopy.outerHTML;
}

function createBridge(api, copyText, clock = Date.now) {
  const prefix = STORAGE_KEY + ":";
  const running = new Map();
  const selected = new Map();
  const offers = new Map();
  const paused = new Set();
  let migration;

  function migrate() {
    migration ??= (async () => {
      const legacy = (await api.storage.local.get(STORAGE_KEY))[STORAGE_KEY];
      if (!legacy) return;
      const key = prefix + legacy.job.id;
      if (!(await api.storage.local.get(key))[key]) await save(legacy);
      await api.storage.local.remove(STORAGE_KEY);
    })().catch(error => {
      migration = undefined;
      throw error;
    });
    return migration;
  }

  async function show(tabId, badge, title) {
    if (tabId === null) return;
    // A tab can close before Firefox reports the download as complete.
    await Promise.allSettled([
      api.browserAction.setBadgeText({tabId, text: badge}),
      api.browserAction.setTitle({tabId, title}),
    ]);
  }

  function ownsTab(transfer) {
    const {tabId, job} = transfer;
    return tabId !== null && (!selected.has(tabId) || selected.get(tabId) === job.id);
  }

  function showTransfer(transfer, badge, title) {
    if (ownsTab(transfer)) return show(transfer.tabId, badge, title);
  }

  async function clear(id) {
    await api.storage.local.remove(prefix + id);
    paused.delete(id);
  }

  async function state(id) {
    const key = prefix + id;
    const transfer = (await api.storage.local.get(key))[key];
    if (transfer && transfer.job.expires_at * 1000 <= clock()) {
      await clear(id);
      return undefined;
    }
    return transfer;
  }

  function save(transfer) {
    return api.storage.local.set({[prefix + transfer.job.id]: transfer});
  }

  async function ids() {
    await migrate();
    const storage = await api.storage.local.get(null);
    return Object.keys(storage).filter(key => key.startsWith(prefix))
      .map(key => key.slice(prefix.length));
  }

  async function readPage(transfer, capture) {
    if (!ownsTab(transfer)) return false;
    const code = "(" + topicPage.toString() + ")(" + JSON.stringify(transfer.job)
      + ", " + sameResource.toString() + ", " + capture + ")";
    let result;
    try {
      [result] = await api.tabs.executeScript(transfer.tabId, {code});
    } catch {
      await showTransfer(transfer, "WAIT", "Open the topic and click ArchiveSift again after browser verification");
      return false;
    }
    if (!result) {
      await showTransfer(transfer, "WAIT", "Open the topic and complete any browser verification");
    }
    return result;
  }

  async function importImages(transfer) {
    const html = await readPage(transfer, true);
    if (!html) return;
    const id = transfer.job.id;
    const message = {type: "page", id, html};
    if (new TextEncoder().encode(html).length > 4 * 1024 * 1024
      || new TextEncoder().encode(JSON.stringify(message)).length > 8 * 1024 * 1024) {
      paused.add(id);
      await showTransfer(transfer, "IMG", "Torrent saved. This topic is too large to import images from Firefox.");
      return;
    }
    await showTransfer(transfer, "IMG", "Torrent saved. Importing the page and images into ArchiveSift.");
    const reply = await api.runtime.sendNativeMessage(HOST, message);
    if (reply.type !== "page_imported") {
      paused.add(id);
      await showTransfer(transfer, "IMG", reply.message || "Torrent saved. ArchiveSift could not import the page and images.");
      return;
    }
    await clear(id);
    if (reply.incomplete) {
      await showTransfer(transfer, "IMG", "Torrent saved. Some images could not be downloaded. Check ArchiveSift image permissions.");
    } else {
      await showTransfer(transfer, "OK", "Torrent saved. " + reply.images + " image(s) in ArchiveSift.");
    }
  }

  async function advance(transfer) {
    const {job} = transfer;
    if (job.torrent_saved) {
      if (ownsTab(transfer)) await importImages(transfer);
      else await clear(job.id);
      return;
    }
    if (transfer.downloadId === undefined) {
      if (!ownsTab(transfer)) {
        await clear(job.id);
        return;
      }
      if (!await readPage(transfer, false)) return;
      transfer.downloadId = await api.downloads.download({
        url: job.attachment,
        filename: "ArchiveSift/" + job.id + "/download.torrent",
        saveAs: false,
        conflictAction: "overwrite",
        headers: [{name: "Referer", value: job.topic}],
      });
      await save(transfer);
    }

    const [file] = await api.downloads.search({id: transfer.downloadId});
    if (!file || file.state === "interrupted") {
      paused.add(job.id);
      await showTransfer(transfer, "ERR", "Firefox download interrupted. Click ArchiveSift to retry.");
      return;
    }
    if (file.state !== "complete") {
      await showTransfer(transfer, "GET", "Firefox is downloading the torrent");
      return;
    }
    if (!file.exists || !sameResource(file.url, job.attachment, job.topic_parameter)) {
      paused.add(job.id);
      await showTransfer(transfer, "ERR", "The downloaded file does not match this topic. Click ArchiveSift to retry.");
      return;
    }
    const reply = await api.runtime.sendNativeMessage(HOST, {
      type: "complete",
      id: job.id,
      attachment: job.attachment,
      filename: file.filename,
    });
    if (reply.type !== "imported") {
      paused.add(job.id);
      await showTransfer(transfer, "ERR", reply.message || "ArchiveSift could not import this torrent");
      return;
    }
    job.torrent_saved = true;
    await save(transfer);
    if (ownsTab(transfer)) await importImages(transfer);
    else await clear(job.id);
  }

  function run(id, task, explicit = false) {
    const previous = running.get(id);
    if (previous && !explicit) return previous;
    const operation = (previous || Promise.resolve()).then(task).catch(async () => {
      paused.add(id);
      const transfer = await state(id).catch(() => undefined);
      if (transfer) {
        await showTransfer(transfer, "ERR", "ArchiveSift could not finish this job. Click to retry.");
      }
    }).finally(() => {
      if (running.get(id) === operation) running.delete(id);
    });
    running.set(id, operation);
    return operation;
  }

  return {
    async click(tab) {
      if (tab.id === undefined) return;
      if (!tab.url || !tab.url.startsWith("https://")) {
        await show(tab.id, "ERR", "Open a supported HTTPS topic first");
        return;
      }
      const offer = Symbol();
      offers.set(tab.id, offer);
      try {
        const reply = await api.runtime.sendNativeMessage(HOST, {
          type: "offer", topic: tab.url, capture_page: true,
        });
        if (offers.get(tab.id) !== offer) return;
        if (reply.type === "error") {
          await show(tab.id, "ERR", reply.message);
          return;
        }
        try {
          await copyText(reply.job?.topic || tab.url);
        } catch {
          // Clipboard access is optional to the native handoff.
        }
        if (offers.get(tab.id) !== offer) return;
        if (reply.type === "imported") {
          await show(tab.id, "OK", "Torrent imported into ArchiveSift");
          return;
        }
        await migrate();
        if (offers.get(tab.id) !== offer) return;
        const id = reply.job.id;
        selected.set(tab.id, id);
        return run(id, async () => {
          const current = await state(id);
          const carry = current?.downloadId;
          const [download] = carry === undefined || reply.job.torrent_saved
            ? [] : await api.downloads.search({id: carry});
          const usable = download && (download.state === "in_progress"
            || (download.state === "complete" && download.exists));
          const transfer = {job: reply.job, tabId: tab.id, downloadId: usable ? carry : undefined};
          paused.delete(id);
          await save(transfer);
          await advance(transfer);
        }, true);
      } catch {
        if (offers.get(tab.id) === offer) {
          await show(tab.id, "ERR", "ArchiveSift's native bridge is unavailable. Click to retry.");
        }
      } finally {
        if (offers.get(tab.id) === offer) offers.delete(tab.id);
      }
    },
    async resume() {
      await Promise.all((await ids()).map(id => run(id, async () => {
        const transfer = await state(id);
        if (transfer && !paused.has(id)) await advance(transfer);
      })));
    },
    async closed(tabId) {
      offers.delete(tabId);
      selected.delete(tabId);
      await Promise.all((await ids()).map(id => run(id, async () => {
        const transfer = await state(id);
        if (transfer?.tabId !== tabId) return;
        if (transfer.job.torrent_saved || transfer.downloadId === undefined) {
          await clear(id);
        } else {
          transfer.tabId = null;
          await save(transfer);
        }
      }, true)));
    },
  };
}

if (typeof browser !== "undefined") {
  const bridge = createBridge(browser, text => navigator.clipboard.writeText(text));
  browser.browserAction.onClicked.addListener(tab => void bridge.click(tab));
  browser.tabs.onUpdated.addListener((id, delta) => {
    if (delta.status === "complete") void bridge.resume();
  });
  browser.tabs.onRemoved.addListener(id => void bridge.closed(id));
  browser.downloads.onChanged.addListener(delta => {
    if (delta.state) void bridge.resume();
  });
  setInterval(() => void bridge.resume(), 2000);
}

if (typeof module !== "undefined") module.exports = {createBridge, sameResource};
