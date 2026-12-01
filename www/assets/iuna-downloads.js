(function () {
  // An attribute rather than an inline script, which the site CSP does not allow.
  var page = document.querySelector("[data-downloads-version]");
  var rawVersion = page ? page.getAttribute("data-downloads-version") : "";
  var version = rawVersion.replace(/^v/, "");
  var tag = "v" + version;
  var base = "/downloads/";

  var artifacts = [
    {
      title: "macOS · Apple silicon",
      description: "Desktop app with a built-in node",
      file: "iuna-" + tag + "-macos-aarch64-desktop.app.zip",
      format: "app.zip"
    },
    {
      title: "Windows · x86_64",
      description: "Desktop installer with a built-in node",
      file: "iuna-" + tag + "-windows-x86_64-desktop-setup.exe",
      format: "setup.exe"
    },
    {
      title: "Linux · x86_64",
      description: "Command-line node and wallet UI server",
      file: "iuna-" + tag + "-linux-x86_64.tar.gz",
      format: "tar.gz"
    },
    {
      title: "Linux · aarch64",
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

  function renderRows(files) {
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
        '<tr>',
        '<td><b>' + escapeHtml(file.title) + '</b><span>' + escapeHtml(file.description) + '</span></td>',
        '<td class="size">' + escapeHtml(formatSize(file.size)) + '</td>',
        '<td><a class="btn" href="' + escapeHtml(base + file.file) + '">' + escapeHtml(file.format) + '</a></td>',
        '</tr>'
      ].join("");
    }).join("");
  }

  function hydrateStaticText() {
    document.querySelectorAll("[data-download-version]").forEach(function (node) {
      node.textContent = tag;
    });
  }

  hydrateStaticText();
  Promise.all(artifacts.map(checkArtifact)).then(function (results) {
    renderRows(results.filter(Boolean));
  });
}());
