(function () {
  // An attribute rather than an inline script, which the site CSP does not allow.
  var page = document.querySelector("[data-downloads-version]");
  var rawVersion = page ? page.getAttribute("data-downloads-version") : "";
  var version = rawVersion.replace(/^v/, "");
  var tag = "v" + version;
  var base = "/downloads/";

  var artifacts = [
    {
      os: "mac",
      title: "macOS · Apple silicon",
      pickTitle: "iuna for macOS",
      pickDescription: "Desktop app with a built-in node, for Apple silicon.",
      description: "Desktop app with a built-in node",
      file: "iuna-" + tag + "-macos-aarch64-desktop.app.zip",
      format: "app.zip"
    },
    {
      os: "windows",
      title: "Windows · x86_64",
      pickTitle: "iuna for Windows",
      pickDescription: "Desktop installer with a built-in node, for x86_64.",
      description: "Desktop installer with a built-in node",
      file: "iuna-" + tag + "-windows-x86_64-desktop-setup.exe",
      format: "setup.exe"
    },
    {
      os: "linux",
      title: "Linux · x86_64",
      pickTitle: "iuna for Linux",
      pickDescription: "Command-line node and wallet UI server, for x86_64.",
      description: "Command-line node and wallet UI server",
      file: "iuna-" + tag + "-linux-x86_64.tar.gz",
      format: "tar.gz"
    },
    {
      os: "linux-arm",
      title: "Linux · aarch64",
      pickTitle: "iuna for Linux on ARM",
      pickDescription: "Command-line node and wallet UI server, for aarch64.",
      description: "Command-line node and wallet UI server for ARM64 Linux",
      file: "iuna-" + tag + "-linux-aarch64.tar.gz",
      format: "tar.gz"
    }
  ];

  function escapeHtml(value) {
    return String(value).replace(/[&<>"']/g, function (character) {
      return {
        "&": "&amp;",
        "<": "&lt;",
        ">": "&gt;",
        '"': "&quot;",
        "'": "&#39;"
      }[character];
    });
  }

  function formatSize(bytes) {
    if (!bytes) {
      return "";
    }
    return (bytes / 1048576).toFixed(1) + " MB";
  }

  // Best guess at the visitor's platform; null when it matches no release (phones, tablets, BSD).
  function detectOs() {
    var agent = navigator.userAgent || "";
    if (/Android|iPhone|iPad|iPod/i.test(agent)) {
      return null;
    }
    if (/Windows/i.test(agent)) {
      return "windows";
    }
    if (/Macintosh|Mac OS X/i.test(agent)) {
      return "mac";
    }
    if (/Linux/i.test(agent)) {
      return /aarch64|arm64/i.test(agent) ? "linux-arm" : "linux";
    }
    return null;
  }

  function checkArtifact(artifact) {
    return fetch(base + artifact.file, { method: "HEAD", cache: "no-store" })
      .then(function (response) {
        if (!response.ok) {
          return null;
        }

        return Object.assign({}, artifact, {
          size: Number(response.headers.get("content-length"))
        });
      })
      .catch(function () {
        return null;
      });
  }

  function renderRows(files, os) {
    var rows = document.querySelector("[data-download-rows]");
    if (!rows) {
      return;
    }

    if (files.length === 0) {
      rows.innerHTML = '<tr><td colspan="3" class="pending">Release files have not been uploaded for this version yet.</td></tr>';
      return;
    }

    rows.innerHTML = files.map(function (file) {
      return [
        '<tr' + (file.os === os ? ' class="mine"' : '') + '>',
        '<td><b>' + escapeHtml(file.title) + '</b><span>' + escapeHtml(file.description) + '</span></td>',
        '<td class="size">' + escapeHtml(formatSize(file.size)) + '</td>',
        '<td><a class="btn" href="' + escapeHtml(base + file.file) + '">' + escapeHtml(file.format) + '</a></td>',
        '</tr>'
      ].join("");
    }).join("");
  }

  function renderPick(files, os) {
    var pick = document.querySelector("[data-download-pick]");
    var file = files.filter(function (candidate) { return candidate.os === os; })[0];
    if (!pick || !file) {
      return;
    }

    pick.querySelector("[data-pick-title]").textContent = file.pickTitle;
    pick.querySelector("[data-pick-description]").textContent = file.pickDescription;
    pick.querySelector("[data-pick-meta]").textContent = [file.format, formatSize(file.size)].filter(Boolean).join(" · ");
    pick.querySelector("[data-pick-link]").setAttribute("href", base + file.file);
    pick.hidden = false;
  }

  function hydrateStaticText() {
    document.querySelectorAll("[data-download-version]").forEach(function (node) {
      node.textContent = tag;
    });
  }

  hydrateStaticText();
  Promise.all(artifacts.map(checkArtifact)).then(function (results) {
    var files = results.filter(Boolean);
    var os = detectOs();
    renderRows(files, os);
    renderPick(files, os);
  });
}());
