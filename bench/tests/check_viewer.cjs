// Run the template's own calculations in Node with plain test doubles for
// the elements it reads and writes. No browser, packages or network required.
const fs = require("node:fs");
const assert = require("node:assert/strict");
const vm = require("node:vm");

const template = fs.readFileSync(__dirname + "/../explore.html", "utf8");
const script = template.split("<script>")[1].split("</script>")[0];
const elements = new Map();
for (const match of template.matchAll(/ id="([\w-]+)"/g)) {
  elements.set(match[1], {
    textContent: "",
    innerHTML: "",
    value: "",
    dataset: {},
    replaceChildren(...options) {
      this.options = options;
      this.value = String(options[0]?.value ?? "");
      this.textContent = this.innerHTML = "";
    },
    insertAdjacentHTML(_, text) { this.innerHTML += text; },
  });
}
elements.get("data").textContent = fs.readFileSync(0, "utf8");
class Option {
  constructor(text, value) { this.text = text; this.value = value; }
}
const document = {
  getElementById(id) {
    assert(elements.has(id), "Missing element " + id);
    return elements.get(id);
  },
  addEventListener() {},
  querySelector(name) { assert.equal(name, "form"); return {}; },
};
const context = vm.createContext({ document, Option, assert });
vm.runInContext(script, context);
const summary = vm.runInContext(`
  const summary = [];
  for (const id of studies) {
    $("study").value = id;
    chooseStudy();
    for (const [i, { a, b }] of selections.entries()) {
      $("contrast").value = String(i);
      const r = a[0];
      const eligible = a.map((v, j) => delivered(v) && delivered(b[j]));
      const result = {
        pair: r.pair, panel: r.panel, series: r.series, baseline: r.arm, candidate: b[0].arm,
        blocks: a.length, clean_blocks: r.rate ? eligible.filter(Boolean).length : null,
      };
      for (const [key] of metrics.slice(0, 4)) {
        metric(key);
        const all = delta(a, b, key);
        const clean = r.rate ? all.filter((_, j) => eligible[j]) : [];
        result["all_" + key + "_median_pct"] = effect(all);
        result["clean_" + key + "_median_pct"] = clean.length ? effect(clean) : null;
        assert.equal($("sensitivity").hidden, eligible.every(Boolean));
        if (sum(a, "expired") + sum(b, "expired")) {
          assert.match($("warning").textContent, /expired before dispatch/);
        }
        if (sum(a, "busy") + sum(b, "busy")) {
          assert.match($("warning").textContent, /rejected on busy lanes/);
        }
        if (repeat(b)) assert.match($("range").textContent, /Median absolute change/);
        if (clean.length && effect(all) * effect(clean) < 0) {
          assert.match($("sensitivity").innerHTML, /Direction changes/);
        }
        assert.equal(($("blocktable").innerHTML.match(/<tr>/g) || []).length, a.length + 1);
        for (const section of ["blocktable", "cards", "health", "details", "history", "plot"]) {
          assert.doesNotMatch($(section).innerHTML, /NaN|undefined|Infinity/);
        }
      }
      summary.push(result);
    }
  }
  summary;
`, context);
process.stdout.write(JSON.stringify(summary));
