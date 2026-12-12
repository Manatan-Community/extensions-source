(() => {
  if (location.origin !== "https://soraraw.com" ||
      document.readyState === "loading" ||
      /just a moment|checking your browser/i.test(document.title)) {
    return false;
  }
  if (window.__manatanSoraResponse) {
    return !window.__manatanSoraResponse.pending;
  }

  // The browser's DOM is already hydrated. Read the original UTF-8 response
  // through a regular same-origin request in the active browser session.
  async function readText(path, byteLimit) {
    const response = await fetch(path, {
      credentials: "same-origin",
      mode: "same-origin",
      redirect: "error",
    });
    if (response.headers.get("cf-mitigated") === "challenge") {
      throw new Error("Failed to bypass Cloudflare");
    }
    if (!response.ok || !response.body) {
      throw new Error("SoraRaw returned HTTP " + response.status);
    }
    const reader = response.body.getReader();
    const decoder = new TextDecoder("utf-8");
    let bytes = 0;
    let text = "";
    while (true) {
      const { value, done } = await reader.read();
      if (done) return text + decoder.decode();
      bytes += value.byteLength;
      if (bytes > byteLimit) {
        await reader.cancel();
        throw new Error("SoraRaw response exceeded its size limit");
      }
      text += decoder.decode(value, { stream: true });
    }
  }

  async function searchCatalog(words) {
    const { m: pages } = JSON.parse(await readText("/config.json", 2_000_000));
    if (!Number.isInteger(pages) || pages < 1 || pages > 52) {
      throw new Error("SoraRaw returned an invalid catalog page count");
    }
    const batchSize = 6;
    const matches = [];
    for (let first = 1; first <= pages; first += batchSize) {
      const batch = await Promise.all(
        Array.from({ length: Math.min(batchSize, pages - first + 1) }, async (_, index) => {
          const path = "/mangas_" + (first + index) + ".json";
          const { list } = JSON.parse(await readText(path, 4 * 1024 * 1024));
          return list.filter(({ name, alt_names, author }) => {
            const text = [name, alt_names, author].join(" ").toLowerCase();
            return words.every((word) => text.includes(word));
          });
        })
      );
      for (const entries of batch) matches.push(...entries);
    }
    return matches;
  }

  window.__manatanSoraResponse = { pending: true };
  MANATAN_SITE_OPERATION
    .then(data => { window.__manatanSoraResponse = { data }; })
    .catch(error => { window.__manatanSoraResponse = { error: String(error.message || error) }; });
  return false;
})()
