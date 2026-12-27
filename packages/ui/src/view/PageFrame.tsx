import { useEffect, useMemo, useRef, useState } from "react";

/**
 * What a page's frame may do. No `allow-same-origin`: the page gets an origin
 * of its own, so it cannot read the app, its storage or its cookies. No
 * popups and no top navigation: it cannot open or become another address. No
 * downloads: a page could save a file of its own making with no click.
 */
export const PAGE_SANDBOX = "allow-scripts allow-forms allow-modals allow-pointer-lock";

/** The most text a page can put in the message box at once. */
export const MAX_DRAFT_CHARS = 4000;

export type PageTheme = "light" | "dark";

/**
 * What a page gets from the app, written as plain script in front of it.
 *
 * `borg.send(text)` offers text for the message box. The app's theme arrives
 * as a message from the frame's parent and lands on `<html data-theme>`.
 *
 * A click on a link goes nowhere, and a form is sent nowhere. The frame may
 * not load an address, and a frame that tries is emptied by the browser,
 * which would cost the person the page for one click or one Enter. The
 * page's own handlers still run. A link to a place in the page (`#id`)
 * scrolls there: in a document with no address of its own the browser would
 * take it for a link to the app.
 *
 * The page gets no peer connections and no frames of its own. A browser does
 * not hold a peer connection to the page's policy, so the page could talk to
 * any machine through one; the objects are taken away here. A frame in the
 * page would be a new set of the same objects that this script never ran in,
 * so a frame is taken out before it loads. This is a barrier with gaps, not
 * a wall: see "Known limits" in `docs/views.md`.
 */
export const PAGE_BRIDGE = `(function(){
var max=${MAX_DRAFT_CHARS};
window.borg={send:function(text){parent.postMessage({borg:"draft",text:String(text).slice(0,max)},"*")}};
["RTCPeerConnection","webkitRTCPeerConnection","RTCDataChannel"].forEach(function(name){
try{Object.defineProperty(window,name,{value:undefined,configurable:false,writable:false})}catch(_){}
});
var frames="iframe,frame,object,embed,fencedframe,portal";
function unframe(node){
if(node.nodeType!==1)return;
if(node.matches(frames)){node.remove();return}
var inside=node.querySelectorAll(frames);
for(var i=0;i<inside.length;i++)inside[i].remove();
}
function watch(root){
new MutationObserver(function(changes){
for(var i=0;i<changes.length;i++)for(var j=0;j<changes[i].addedNodes.length;j++)unframe(changes[i].addedNodes[j]);
}).observe(root,{childList:true,subtree:true});
}
watch(document);
var attachShadow=Element.prototype.attachShadow;
Element.prototype.attachShadow=function(){var root=attachShadow.apply(this,arguments);watch(root);return root};
addEventListener("message",function(e){
if(e.source!==parent||!e.data||e.data.borg!=="theme")return;
var theme=e.data.theme==="dark"?"dark":"light";
document.documentElement.setAttribute("data-theme",theme);
var meta=document.querySelector('meta[name="color-scheme"]');
if(meta)meta.setAttribute("content",theme);
});
addEventListener("click",function(e){
var a=e.target&&e.target.closest?e.target.closest("a[href]"):null;
if(!a)return;
var href=a.getAttribute("href")||"";
if(/^\\s*javascript:/i.test(href))return;
e.preventDefault();
if(href.charAt(0)!=="#")return;
var id=href.slice(1);
try{id=decodeURIComponent(id)}catch(_){}
var to=id?document.getElementById(id)||document.getElementsByName(id)[0]:document.documentElement;
if(to)to.scrollIntoView();
},true);
addEventListener("submit",function(e){e.preventDefault()},true);
HTMLFormElement.prototype.submit=function(){};
})();`;

function attribute(text: string): string {
  return text
    .replace(/&/g, "&amp;")
    .replace(/"/g, "&quot;")
    .replace(/</g, "&lt;")
    .replace(/>/g, "&gt;");
}

/**
 * The document a page's frame is given: the policy, then the page.
 *
 * The policy stands before anything the page wrote, so no script of the page
 * runs ahead of it. The page's own doctype, `<html>` and `<head>` tags are
 * then no more than what a browser already has open, and it skips them.
 */
export function framedPage(html: string, policy: string, theme: PageTheme): string {
  return (
    `<!doctype html><html data-theme="${theme}"><head>` +
    `<meta http-equiv="Content-Security-Policy" content="${attribute(policy)}">` +
    `<meta name="color-scheme" content="${theme}">` +
    `<script>${PAGE_BRIDGE}</script>` +
    html
  );
}

/**
 * A page the agent wrote, shown as untrusted content.
 *
 * The frame has no origin and the policy gives the page no network. What
 * stops the frame from going to another address is the app's own policy
 * (`frame-src 'none'` in the document that holds this frame), so this
 * component must only be mounted in such a document.
 */
export function PageFrame({
  html,
  policy,
  title,
  theme,
  onDraft,
}: {
  /** The page as the agent wrote it. */
  html: string;
  /** The content security policy the daemon made for it. Never empty. */
  policy: string;
  /** What assistive technology calls the frame. */
  title: string;
  /** The app's theme, which the page is told. */
  theme: PageTheme;
  /** Takes text the page offers for the message box. */
  onDraft?: (text: string) => void;
}) {
  const frame = useRef<HTMLIFrameElement>(null);
  // The theme the page starts in. A change after that is told to the page: a
  // new document would lose what the person did in it.
  const [startTheme] = useState(theme);
  const source = useMemo(() => framedPage(html, policy, startTheme), [html, policy, startTheme]);

  // The frame is given one document. When it loads a second time the page
  // went to an address, the app's policy refused it, and the browser left
  // the frame empty. Say so; an empty frame says nothing.
  const loads = useRef(0);
  const [left, setLeft] = useState(false);
  useEffect(() => {
    loads.current = 0;
    setLeft(false);
  }, [source]);

  const tellTheme = () =>
    // The frame has no origin to name, and the theme is no secret.
    frame.current?.contentWindow?.postMessage({ borg: "theme", theme }, "*");
  useEffect(tellTheme, [theme]);

  useEffect(() => {
    if (!onDraft) return;
    const onMessage = (event: MessageEvent) => {
      // Only this frame speaks here, and what it says is text and no more.
      if (!frame.current || event.source !== frame.current.contentWindow) return;
      // And only while the person works in the page. A page that could add
      // text while they type in the message box could add it just before
      // their Enter.
      if (document.activeElement !== frame.current) return;
      const data = event.data as { borg?: unknown; text?: unknown } | null;
      if (!data || data.borg !== "draft" || typeof data.text !== "string") return;
      const text = data.text.slice(0, MAX_DRAFT_CHARS).trim();
      if (text !== "") onDraft(text);
    };
    window.addEventListener("message", onMessage);
    return () => window.removeEventListener("message", onMessage);
  }, [onDraft]);

  if (left) {
    return (
      <div role="alert" className="flex flex-col items-start gap-3 p-4">
        <p className="m-0 text-[13px] leading-[1.5] text-ink2">
          This page tried to open another address. Borg stopped it.
        </p>
        <button
          type="button"
          onClick={() => {
            loads.current = 0;
            setLeft(false);
          }}
          className="h-8 cursor-pointer rounded-[8px] border border-field bg-surface px-3 text-[12.5px] font-medium text-ink hover:border-focus"
        >
          Show the page again
        </button>
      </div>
    );
  }

  return (
    <iframe
      ref={frame}
      title={title}
      sandbox={PAGE_SANDBOX}
      referrerPolicy="no-referrer"
      srcDoc={source}
      onLoad={() => {
        loads.current += 1;
        if (loads.current > 1) setLeft(true);
        else tellTheme();
      }}
      className="block h-full w-full border-0"
    />
  );
}
