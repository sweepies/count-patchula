import { existsSync, readFileSync } from "node:fs";
import { defineConfig } from "astro/config";
import { satteri } from "@astrojs/markdown-satteri";
import sitemap from "@astrojs/sitemap";
import starlight from "@astrojs/starlight";
import starlightDocSearch from "@astrojs/starlight-docsearch";
import starlightLinksValidator from "starlight-links-validator";
import starlightLlmsTxt from "starlight-llms-txt";
import markdownPages from "./src/plugins/markdown-pages.mjs";
import { versionCheck, versionPlugin } from "./src/plugins/version.mjs";

const site = "https://count-patchula.sweepy.dev";
const repo = "https://github.com/sweepies/count-patchula";
const raw = "https://raw.githubusercontent.com/sweepies/count-patchula/main";
const read = (file) => readFileSync(new URL(file, import.meta.url), "utf8");

/**
 * The agent setup instructions and the patchula skill are fetched from the
 * repository, not the site, so the links validator never sees them. Their links
 * to the site must reach a page, and a heading on it, or a file such as
 * llms.txt, at the root, which is what they link to.
 */
function agentLinks() {
  const files = ["./agent-setup.md", "../skills/patchula/SKILL.md"];
  const url = new RegExp(`${site.replace(/[.]/g, "\\.")}(/(?:[^\\s)]*[^\\s).,])?)?`, "g");
  return {
    name: "patchula-agent-links",
    hooks: {
      "astro:build:done": ({ dir }) => {
        const broken = [];
        for (const file of files) {
          for (const [link, href = "/"] of read(file).matchAll(url)) {
            const [path, anchor] = href.split("#");
            // A file such as /llms.txt is checked as it is; a page as its index.html.
            const target = /\.\w+$/.test(path) ? path : `${path.replace(/\/?$/, "/")}index.html`;
            const page = new URL(`.${target}`, dir);
            if (!existsSync(page) || (anchor && !readFileSync(page, "utf8").includes(` id="${anchor}"`))) {
              broken.push(`${file}: ${link}`);
            }
          }
        }
        if (broken.length) throw new Error(`Broken links to the site:\n${broken.join("\n")}`);
      },
    },
  };
}

/**
 * Search is Algolia DocSearch when all three values are set at build time, and
 * Starlight's Pagefind index otherwise. The search-only API key is public by
 * design. Setting only some of them is a mistake, so it fails the build.
 */
function docSearch() {
  const env = {
    appId: "PUBLIC_DOCSEARCH_APP_ID",
    apiKey: "PUBLIC_DOCSEARCH_API_KEY",
    indexName: "PUBLIC_DOCSEARCH_INDEX_NAME",
  };
  const options = Object.fromEntries(Object.entries(env).map(([key, name]) => [key, process.env[name]]));
  const missing = Object.entries(env).filter(([key]) => !options[key]);
  if (missing.length === 3) return [];
  if (missing.length) {
    throw new Error(`DocSearch needs all three variables; missing ${missing.map(([, name]) => name).join(", ")}`);
  }
  const { indexName, ...rest } = options;
  return [starlightDocSearch({ ...rest, indices: [indexName] })];
}

const sidebar = [
  {
    label: "Start here",
    items: [
      { label: "Getting started", slug: "getting-started" },
      { label: "Installation", slug: "installation" },
      { label: "How it works", slug: "guide/how-it-works" },
    ],
  },
  {
    label: "Run the Count",
    items: [
      {
        label: "GitHub App server",
        slug: "guide/server",
        badge: { text: "Recommended", variant: "default" },
      },
      { label: "Run with GitHub Actions", slug: "guide/github-actions" },
      { label: "Running locally", slug: "guide/local" },
      { label: "Terminal UI", slug: "guide/tui" },
      { label: "Applying updates", slug: "guide/apply" },
    ],
  },
  {
    label: "Operate a server",
    collapsed: true,
    items: [
      { label: "Creating a GitHub App", slug: "server/app" },
      { label: "Settings and credentials", slug: "server/settings" },
      { label: "Deployment", slug: "server/deployment" },
      { label: "Monitoring", slug: "server/monitoring" },
      { label: "Webhooks and scheduling", slug: "server/events" },
      { label: "Remote commands", slug: "server/remote" },
      { label: "Repository API", slug: "server/api" },
    ],
  },
  {
    label: "Manage pull requests",
    collapsed: true,
    items: [
      { label: "Understanding the dashboard", slug: "guide/dashboard" },
      { label: "Branches and commits", slug: "guide/pull-requests" },
      { label: "Batching", slug: "guide/batch" },
      { label: "Auto-merge", slug: "guide/auto-merge" },
      { label: "Lockfile maintenance", slug: "guide/lockfile-maintenance" },
      { label: "Release notes", slug: "guide/release-notes" },
    ],
  },
  {
    label: "Configure updates",
    collapsed: true,
    items: [
      { label: "Configuration basics", slug: "guide/configuration" },
      { label: "Rules and selectors", slug: "guide/rules" },
      { label: "Grouping updates", slug: "guide/grouping" },
      { label: "Version policies", slug: "guide/versioning" },
      { label: "Release age and channels", slug: "guide/lookup-policy" },
      { label: "Security updates", slug: "guide/security" },
      { label: "Private registries", slug: "guide/private-registries" },
      { label: "Custom extractors", slug: "guide/extractors" },
    ],
  },
  {
    label: "Ecosystems",
    collapsed: true,
    items: [
      { label: "Support overview", slug: "ecosystems/overview" },
      { label: "JavaScript and TypeScript", slug: "ecosystems/javascript" },
      { label: "Rust", slug: "ecosystems/rust" },
      { label: "Go", slug: "ecosystems/go" },
      { label: "Python", slug: "ecosystems/python" },
      { label: "Containers and Kubernetes", slug: "ecosystems/containers" },
      { label: "Helm", slug: "ecosystems/helm" },
      { label: "GitHub Actions", slug: "ecosystems/github-actions" },
      { label: "mise", slug: "guide/mise" },
      { label: "Terraform", slug: "ecosystems/terraform" },
      { label: "Maven and Gradle", slug: "ecosystems/java" },
      { label: ".NET and NuGet", slug: "ecosystems/dotnet" },
      { label: "Ruby", slug: "ecosystems/ruby" },
      { label: "PHP", slug: "ecosystems/php" },
      { label: "Pkl", slug: "ecosystems/pkl" },
      { label: "Nix", slug: "ecosystems/nix" },
      { label: "APM", slug: "ecosystems/apm" },
      { label: "GitLab CI and Woodpecker", slug: "ecosystems/ci" },
      { label: "Developer tools", slug: "ecosystems/developer-tools" },
    ],
  },
  {
    label: "Fix a problem",
    collapsed: true,
    items: [
      { label: "Missing updates", slug: "troubleshooting/missing-updates" },
      { label: "Failed lookups", slug: "troubleshooting/failed-lookups" },
      { label: "Lockfile failures", slug: "troubleshooting/lockfiles" },
      { label: "Stuck pull requests", slug: "troubleshooting/pull-requests" },
    ],
  },
  {
    label: "Compare and migrate",
    collapsed: true,
    items: [
      { label: "Coming from Renovate", slug: "renovate/migrating" },
      { label: "Differences from Renovate", slug: "renovate/departures" },
      { label: "Count Patchula vs Renovate", slug: "compare/renovate" },
      { label: "Count Patchula vs Dependabot", slug: "compare/dependabot" },
    ],
  },
  {
    label: "Reference",
    collapsed: true,
    items: [
      { label: "CLI commands", slug: "reference/cli" },
      { label: "Configuration schema", slug: "reference/configuration" },
      { label: "Operator settings", slug: "reference/settings" },
      { label: "Environment variables", slug: "reference/environment" },
      { label: "JSON report", slug: "reference/report" },
      { label: "Managers", slug: "guide/managers" },
      { label: "Sources", slug: "guide/sources" },
      { label: "Lockfiles", slug: "guide/lockfiles" },
      { label: "Compatibility matrix", slug: "renovate/compatibility" },
    ],
  },
  {
    label: "About",
    collapsed: true,
    items: [
      { label: "Benchmarks", slug: "benchmarks" },
    ],
  },
  {
    label: "Internals",
    collapsed: true,
    items: [
      { label: "Overview", slug: "internals" },
      { label: "Architecture", slug: "internals/design" },
      { label: "Engine", slug: "internals/engine" },
      { label: "SQLite cache", slug: "internals/cache" },
      { label: "Scheduling", slug: "internals/scheduler" },
      { label: "GitHub client", slug: "internals/github-client" },
      { label: "Running lockfile tools", slug: "internals/tools" },
      { label: "Running mise", slug: "internals/mise" },
      { label: "Threat model", slug: "internals/threat-model" },
      { label: "Image SBOM advisories", slug: "internals/image-sboms" },
      { label: "HTTP fixtures", slug: "internals/http-testing" },
    ],
  },
];

/**
 * The page index at the top of llms.txt: every sidebar page, by group, linked
 * to its Markdown copy and described by its frontmatter description.
 */
function pageIndex() {
  const description = (slug) => {
    const file = [".md", ".mdx", "/index.md", "/index.mdx"]
      .map((ext) => new URL(`./src/content/docs/${slug}${ext}`, import.meta.url))
      .find(existsSync);
    const match = file && readFileSync(file, "utf8").match(/^description: "?(.*?)"?$/m);
    if (!match) throw new Error(`llms.txt: ${slug} has no description`);
    return match[1];
  };
  return sidebar
    .map(({ label, items }) => {
      const pages = items.map(
        (item) => `  - [${item.label}](${site}/${item.slug}/index.md): ${description(item.slug)}`,
      );
      return [`- ${label}`, ...pages].join("\n");
    })
    .join("\n");
}

export default defineConfig({
  site,
  markdown: {
    processor: satteri({
      // `### Heading {#id}` keeps the stable anchors other tools link to.
      features: { headingAttributes: true },
      mdastPlugins: [versionPlugin],
    }),
  },
  integrations: [
    agentLinks(),
    versionCheck(),
    sitemap(),
    starlight({
      title: "Count Patchula",
      description:
        "A modern dependency updater with strong defaults. He never sleeps. Neither do your CVEs.",
      logo: { src: "./src/assets/logo.svg", alt: "Count Patchula, a bat holding a wrench" },
      favicon: "/favicon.svg",
      head: [
        { tag: "link", attrs: { rel: "apple-touch-icon", href: "/apple-touch-icon.png" } },
        { tag: "meta", attrs: { name: "theme-color", content: "#e85a4f" } },
        // Link previews only load absolute image URLs.
        { tag: "meta", attrs: { property: "og:image", content: `${site}/og.png` } },
        { tag: "meta", attrs: { property: "og:image:width", content: "1200" } },
        { tag: "meta", attrs: { property: "og:image:height", content: "630" } },
        {
          tag: "meta",
          attrs: {
            property: "og:image:alt",
            content: "Count Patchula, a bat holding a wrench: vants to update your deps.",
          },
        },
        { tag: "meta", attrs: { name: "twitter:image", content: `${site}/og.png` } },
        { tag: "meta", attrs: { name: "algolia-site-verification", content: "00975EB341369C04" } },
      ],
      social: [{ icon: "github", label: "GitHub", href: repo }],
      editLink: { baseUrl: `${repo}/edit/main/docs/` },
      // 404.astro renders the not-found page with the hero layout.
      disable404Route: true,
      customCss: ["@fontsource/righteous/latin-400.css", "./src/styles/custom.css"],
      components: { Footer: "./src/components/Footer.astro" },
      expressiveCode: {
        themes: ["github-dark", "github-light"],
        // Code frames take the site's background and borders instead of the theme's.
        useStarlightUiThemeColors: true,
        styleOverrides: { borderRadius: "0.5rem" },
      },
      routeMiddleware: "./src/routeData.ts",
      plugins: [
        starlightLinksValidator(),
        ...docSearch(),
        markdownPages(),
        starlightLlmsTxt({
          description:
            "Count Patchula is a dependency update bot for GitHub, written in Rust, and an alternative to Renovate. The binary is `patchula`. It opens one pull request per update, with regenerated lockfiles, release notes and security advisories, and is configured with a `patchula.pkl` file in Pkl.",
          details: [
            "Every page is also served as Markdown: request its URL with `Accept: text/markdown`, or add `index.md` to it.",
            "",
            `A coding agent setting the Count up in a repository should follow the [agent setup instructions](${raw}/docs/agent-setup.md).`,
            "",
            pageIndex(),
          ].join("\n"),
          optionalLinks: [
            {
              label: "patchula skill",
              url: `${raw}/skills/patchula/SKILL.md`,
              description: "the agent skill for using the patchula CLI",
            },
            { label: "Source code", url: repo },
          ],
          customSets: [
            {
              label: "Guides",
              paths: ["getting-started", "installation", "guide/**", "ecosystems/**", "server/**", "troubleshooting/**"],
              description: "installing, configuring and running the Count",
            },
            {
              label: "Reference",
              paths: ["reference/**"],
              description: "the CLI, the configuration and settings schemas, environment variables and the JSON report",
            },
            {
              label: "Comparisons",
              paths: ["compare/**"],
              description: "how the Count compares with Renovate and Dependabot, and when to choose each",
            },
            {
              label: "Coming from Renovate",
              paths: ["renovate/**"],
              description: "the compatibility matrix, migrating a config, and departures from Renovate",
            },
            {
              label: "Internals",
              paths: ["internals/**"],
              description: "architecture, cache and HTTP test design, for contributors",
            },
          ],
          // The abridged set leaves out contributor-facing pages.
          exclude: ["internals/**", "benchmarks"],
          demote: ["internals/**"],
        }),
      ],
      sidebar,
    }),
  ],
});
