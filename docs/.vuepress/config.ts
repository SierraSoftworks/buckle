import { defineUserConfig, PageHeader } from "vuepress";
import { viteBundler } from "@vuepress/bundler-vite";
import { defaultTheme } from "@vuepress/theme-default";
import { path } from "@vuepress/utils";

import { registerComponentsPlugin } from "@vuepress/plugin-register-components";

import { referencePlugin } from "./reference";

function htmlDecode(input: string): string {
    return input.replace("&#39;", "'").replace("&amp;", "&").replace("&quot;", '"');
}

function fixPageHeader(header: PageHeader) {
    header.title = htmlDecode(header.title);
    header.children.forEach((child) => fixPageHeader(child));
}

const sections = {
    guide: {
        text: "Getting Started",
        items: [
            { link: "/guide/README.md" },
            { link: "/guide/installation.md" },
            { link: "/guide/standalone.md" },
            { link: "/guide/fleet.md" },
        ],
    },
    agent: {
        text: "Agent",
        items: [
            { link: "/agent/README.md" },
            { link: "/agent/local.md" },
            { link: "/agent/agent.md" },
            { link: "/agent/server.md" },
            { link: "/agent/maintenance.md" },
            { link: "/agent/facts.md" },
        ],
    },
    units: {
        text: "Units",
        items: [
            { link: "/units/README.md" },
            { link: "/units/fleet.md" },
            { link: "/units/host.md" },
            { link: "/units/clusters.md" },
            { link: "/units/terraform.md" },
            { link: "/units/plugins.md" },
            { link: "/units/expressions.md" },
            { link: "/units/secrets.md" },
            { link: "/units/health.md" },
        ],
    },
    tasks: {
        text: "Tasks",
        items: [
            { link: "/units/tasks/README.md" },
            { link: "/units/tasks/files.md" },
            { link: "/units/tasks/downloads.md" },
            { link: "/units/tasks/packages.md" },
            { link: "/units/tasks/services.md" },
            { link: "/units/tasks/firewall.md" },
            { link: "/units/tasks/users.md" },
            { link: "/units/tasks/system.md" },
            { link: "/units/tasks/commands.md" },
        ],
    },
    operations: {
        text: "Operations",
        items: [
            { link: "/operations/README.md" },
            { link: "/operations/bootstrapping.md" },
            { link: "/operations/rollouts.md" },
            { link: "/operations/recovery.md" },
            { link: "/operations/hosts.md" },
            { link: "/operations/upgrading.md" },
        ],
    },
};

export default defineUserConfig({
    lang: "en-GB",
    title: "Buckle",
    description: "Lightweight fleet configuration with phased, health-gated rollouts.",

    head: [
        ["meta", {
            name: "description",
            content: "Documentation for Buckle, a single-binary fleet configuration tool with phased, health-gated rollouts.",
        }],
        ["link", { rel: "icon", href: "/favicon.ico" }],
        ["script", {
            async: "",
            src: "https://analytics.sierrasoftworks.com/tracker.js",
            "data-api": "https://analytics.sierrasoftworks.com",
            "data-auto-capture-exceptions": "true",
        }],
    ],

    // docs/design/ holds the design document, which is not part of the site.
    pagePatterns: ["**/*.md", "!.vuepress", "!node_modules", "!design"],

    // The theme helper imports a VuePress `@temp` module, which only resolves when
    // it is bundled into the SSR build rather than loaded from node_modules.
    bundler: viteBundler({
        viteOptions: { ssr: { noExternal: ["@vuepress/theme-helper"] } },
    }),

    extendsPage(page, _app) {
        const fixedHeaders = page.headers || [];
        fixedHeaders.forEach((header) => fixPageHeader(header));
    },

    extendsMarkdown(md) {
        md.use(referencePlugin);
    },

    theme: defaultTheme({
        logo: {
            light: "https://cdn.sierrasoftworks.com/logos/icon.png",
            dark: "https://cdn.sierrasoftworks.com/logos/icon_light.png",
        },

        socialLinks: [
            { icon: "github", link: "https://github.com/SierraSoftworks/buckle" },
        ],

        editLink: {
            pattern: "https://github.com/SierraSoftworks/buckle/edit/main/docs/:path",
            text: "Edit this page on GitHub",
        },

        nav: [
            { text: "Getting Started", link: "/guide/" },
            { text: "Agent", link: "/agent/" },
            {
                text: "Units",
                items: [sections.units, sections.tasks],
            },
            { text: "Operations", link: "/operations/" },
            {
                text: "Download",
                link: "https://github.com/SierraSoftworks/buckle/releases",
                target: "_blank",
            },
            {
                text: "Report an Issue",
                link: "https://github.com/SierraSoftworks/buckle/issues/new",
                target: "_blank",
            },
        ],

        sidebar: {
            "/guide/": [sections.guide],
            "/agent/": [sections.agent],
            "/units/": [sections.units, sections.tasks],
            "/operations/": [sections.operations],
        },
    }),

    plugins: [
        registerComponentsPlugin({
            componentsDir: path.resolve(__dirname, "./components"),
        }),
    ],
});
