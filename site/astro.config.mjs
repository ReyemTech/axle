// @ts-check
import { defineConfig } from 'astro/config';
import starlight from '@astrojs/starlight';
import starlightLinksValidator from 'starlight-links-validator';
import repoLinks from './src/repo-links.mjs';

export default defineConfig({
  site: 'https://axle.reyem.tech',
  integrations: [
    repoLinks(),
    starlight({
      title: 'Axle',
      logo: {
        light: './src/assets/axle-horizontal-color.svg',
        dark: './src/assets/axle-horizontal-reversed.svg',
        replacesTitle: true,
      },
      favicon: '/favicon.svg',
      social: [{ icon: 'github', label: 'GitHub', href: 'https://github.com/ReyemTech/axle' }],
      customCss: ['./src/styles/axle.css'],
      components: { MarkdownContent: './src/components/MarkdownContent.astro' },
      plugins: [
        starlightLinksValidator({
          // The docs show the local server's address (http://127.0.0.1:7420) on purpose.
          errorOnLocalLinks: false,
          // shortcut: docs/fleets.md is linked but not written yet; drop this once it lands.
          exclude: ['/fleets/'],
        }),
      ],
      sidebar: [
        { label: 'Start here', items: ['getting-started', 'cli', 'concepts'] },
        {
          label: 'Use',
          items: ['mcp-tools', 'roadmaps', 'specs', 'web-ui', 'delivery', 'guardrails', 'task-sources', 'process-metrics'],
        },
        { label: 'Harnesses', collapsed: true, items: [{ autogenerate: { directory: 'harnesses' } }] },
        { label: 'Deploy', items: ['deploy/local', 'deploy/docker', 'deploy/kubernetes', 'deploy/backup'] },
        {
          label: 'Run',
          items: [
            'local-cargo-cache',
            'configuration',
            'engine',
            'monitoring',
            'security',
            'extensions',
            'troubleshooting',
            'faq',
          ],
        },
        { label: 'Reference', items: ['http-api', 'architecture', 'embedding'] },
        { label: 'Project', items: ['releasing'] },
      ],
    }),
  ],
});
