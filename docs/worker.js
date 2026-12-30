// Serves the site's static assets, and each page's Markdown copy (written at
// build time as <page>/index.md) to requests that prefer text/markdown. Those
// requests also get a Markdown body with a 404.
// Requests for _astro/ and pagefind/ files go straight to the assets; see
// run_worker_first in wrangler.jsonc.

export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    const markdownPreferred = prefersMarkdown(request.headers.get("Accept"));
    if (markdownPreferred && url.pathname.endsWith("/")) {
      const markdown = await env.ASSETS.fetch(new URL(`${url.pathname}index.md`, url), request);
      // A 304 answers a conditional request for the Markdown copy itself.
      if (markdown.ok || markdown.status === 304) {
        const response = negotiated(markdown);
        response.headers.set("Content-Type", "text/markdown; charset=utf-8");
        return response;
      }
    }
    const response = await env.ASSETS.fetch(request);
    if (markdownPreferred && response.status === 404) return markdownNotFound(url.origin);
    // The assets redirect /page to /page/ with a 307. A page's address never
    // changes back, and a permanent redirect tells search engines to keep /page/.
    if (response.status === 307) return new Response(null, { status: 308, headers: response.headers });
    return response.headers.get("Content-Type")?.startsWith("text/html") ? negotiated(response) : response;
  },
};

/** The Markdown counterpart of the 404 page, with links to find the right one. */
function markdownNotFound(origin) {
  const body = `# Page not found

There is nothing at this address. Check the URL, or find the page from one of these:

- [Documentation index for agents](${origin}/llms.txt)
- [Getting started](${origin}/getting-started/)
- [Sitemap](${origin}/sitemap-index.xml)
`;
  return new Response(body, {
    status: 404,
    headers: {
      "Content-Type": "text/markdown; charset=utf-8",
      "Cache-Control": "public, max-age=0, must-revalidate",
      Vary: "Accept",
    },
  });
}

/** A copy of the response that caches keep apart by Accept. */
function negotiated(response) {
  const copy = new Response(response.body, response);
  copy.headers.append("Vary", "Accept");
  return copy;
}

/** Whether an Accept header ranks text/markdown at least as high as text/html. */
export function prefersMarkdown(accept) {
  if (!accept) return false;
  const quality = {};
  for (const range of accept.split(",")) {
    const [type, ...params] = range.split(";").map((part) => part.trim().toLowerCase());
    const q = params.find((param) => param.startsWith("q="));
    quality[type] = q ? Number(q.slice(2)) : 1;
  }
  const markdown = quality["text/markdown"] ?? 0;
  return markdown > 0 && markdown >= (quality["text/html"] ?? quality["text/*"] ?? quality["*/*"] ?? 0);
}
