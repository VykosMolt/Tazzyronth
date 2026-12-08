// Runs the served dashboard page's script (from stdin) against stand-in DOM objects and prints
// the text each element ends up with. A syntax or render error exits non-zero.
const vm = require("vm");
const html = require("fs").readFileSync(0, "utf8");
const script = html.match(/<script>([\s\S]*)<\/script>/)[1];

class Node {
  constructor(text = "") { this.kids = []; this.style = {}; this.text = text; }
  append(...k) { this.kids.push(...k); }
  replaceChildren(...k) { this.kids = k; }
  get textContent() { return this.text + this.kids.map(k => k.textContent ?? k).join(""); }
  set textContent(t) { this.text = t; this.kids = []; }
}
class HTMLTableCellElement extends Node {}
const ids = {};
const document = {
  getElementById: id => ids[id] ??= new Node(),
  createElement: tag => tag === "td" ? new HTMLTableCellElement() : new Node(),
  createTextNode: t => new Node(t),
};
vm.runInNewContext(script, { document, Node, HTMLTableCellElement, URLSearchParams, setInterval() {}, setTimeout() {}, clearTimeout() {}, fetch: async () => { throw new Error("offline"); }, location: {} });
console.log(JSON.stringify(Object.fromEntries(Object.entries(ids).map(([k, v]) => [k, { text: v.textContent, hidden: !!v.hidden }]))));
