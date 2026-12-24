// Renders docs/*.md. The address is #<guide> or #<guide>--<heading>.
(function () {
  var GITHUB = "https://github.com/xmonader/chvm/blob/main/docs/";
  var content = document.getElementById("content");
  var toc = document.getElementById("toc");
  var links = Array.prototype.slice.call(document.querySelectorAll("#sidenav a"));
  var cache = {};
  var shown = null;

  function guide(id) {
    var link = links.filter(function (a) { return a.dataset.id === id; })[0] || links[0];
    return { id: link.dataset.id, title: link.textContent, file: link.dataset.id + ".md", link: link };
  }

  function address() {
    var hash = decodeURIComponent(location.hash.slice(1));
    var cut = hash.indexOf("--");
    return {
      doc: guide(cut < 0 ? hash : hash.slice(0, cut)),
      anchor: cut < 0 ? "" : hash.slice(cut + 2)
    };
  }

  // Runs of hyphens collapse, so that GitHub's "a--b" finds "a-b".
  function slug(s) {
    return s.toLowerCase().trim().replace(/[^\w\s-]/g, "").replace(/[\s-]+/g, "-");
  }

  function identify() {
    var seen = {};
    content.querySelectorAll("h1, h2, h3, h4").forEach(function (h) {
      var id = slug(h.textContent);
      if (seen[id]) id += "-" + seen[id]++;
      else seen[id] = 1;
      h.id = id;
    });
  }

  // The guides link to each other as "file.md#anchor", which works on GitHub.
  // Other relative links point at files that only GitHub serves as text.
  function fixLinks(doc) {
    content.querySelectorAll("a[href]").forEach(function (a) {
      var href = a.getAttribute("href");
      if (/^[a-z]+:/i.test(href)) return;
      var m = /^([\w-]+)?(\.md)?(?:#(.+))?$/.exec(href);
      var known = m && (!m[1] || (m[2] && guide(m[1]).id === m[1]));
      if (known && (m[1] || m[3])) {
        a.setAttribute("href", "#" + (m[1] || doc.id) + (m[3] ? "--" + m[3] : ""));
      } else {
        a.href = new URL(href, GITHUB).href;
      }
    });
  }

  function buildToc(doc) {
    toc.textContent = "";
    var heads = content.querySelectorAll("h2, h3");
    if (!heads.length) return;
    var title = document.createElement("h2");
    title.textContent = "On this page";
    toc.appendChild(title);
    heads.forEach(function (h) {
      var a = document.createElement("a");
      a.href = "#" + doc.id + "--" + h.id;
      a.textContent = h.textContent;
      if (h.tagName === "H3") a.className = "h3";
      a.dataset.target = h.id;
      toc.appendChild(a);
    });
  }

  function spy() {
    var current = null;
    content.querySelectorAll("h2, h3").forEach(function (h) {
      if (h.getBoundingClientRect().top < 90) current = h.id;
    });
    toc.querySelectorAll("a").forEach(function (a) {
      if (a.dataset.target === current) a.setAttribute("aria-current", "location");
      else a.removeAttribute("aria-current");
    });
  }

  // Wide tables and code blocks scroll by themselves, also from the keyboard.
  function wrapWide() {
    content.querySelectorAll("table").forEach(function (table) {
      var box = document.createElement("div");
      box.className = "scroll";
      table.parentNode.insertBefore(box, table);
      box.appendChild(table);
    });
    content.querySelectorAll("pre, .scroll").forEach(function (el) { el.tabIndex = 0; });
  }

  function source(doc) {
    var p = document.createElement("p");
    p.className = "md-foot";
    var a = document.createElement("a");
    a.href = GITHUB + doc.file;
    a.textContent = "Read " + doc.file + " on GitHub";
    p.appendChild(a);
    content.appendChild(p);
  }

  function render(doc, text) {
    content.innerHTML = marked.parse(text, { gfm: true });
    identify();
    if (window.hljs) {
      content.querySelectorAll('pre code[class*="language-"]').forEach(function (block) {
        window.hljs.highlightElement(block);
      });
    }
    wrapWide();
    fixLinks(doc);
    buildToc(doc);
    source(doc);
    shown = doc.id;
  }

  function goTo(anchor) {
    var el = anchor && document.getElementById(slug(anchor));
    if (el) el.scrollIntoView();
    else window.scrollTo(0, 0);
    spy();
  }

  function fail(doc, error) {
    shown = null;
    toc.textContent = "";
    content.innerHTML = "<h1></h1><p class='err'></p><p>You can <a></a> instead.</p>";
    content.querySelector("h1").textContent = doc.title;
    content.querySelector(".err").textContent = "Could not load " + doc.file + " (" + error.message + ").";
    var a = content.querySelector("a");
    a.href = GITHUB + doc.file;
    a.textContent = "read " + doc.file + " on GitHub";
  }

  function load() {
    var at = address();
    var doc = at.doc;
    links.forEach(function (a) { a.removeAttribute("aria-current"); });
    doc.link.setAttribute("aria-current", "page");
    document.title = doc.title + ": chvm documentation";

    if (shown === doc.id) return goTo(at.anchor);
    var text = cache[doc.id];
    var wanted = text !== undefined ? Promise.resolve(text) : fetch(doc.file, { cache: "no-cache" })
      .then(function (r) {
        if (!r.ok) throw new Error("HTTP " + r.status);
        return r.text();
      });
    if (text === undefined) content.textContent = "Loading " + doc.title + "...";
    wanted.then(function (t) {
      cache[doc.id] = t;
      // Another guide may have been chosen meanwhile.
      if (address().doc.id !== doc.id) return;
      render(doc, t);
      goTo(address().anchor);
    }).catch(function (error) {
      if (address().doc.id === doc.id) fail(doc, error);
    });
  }

  // The skip link must not change the hash, which names the guide.
  document.querySelector(".skip").addEventListener("click", function (e) {
    e.preventDefault();
    content.focus();
  });
  window.addEventListener("scroll", spy, { passive: true });
  window.addEventListener("hashchange", load);
  load();
})();
