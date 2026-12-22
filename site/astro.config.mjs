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
      components: {
        MarkdownContent: './src/components/MarkdownContent.astro',
        Footer: './src/components/Footer.astro',
      },
      plugins: [
        starlightLinksValidator({
          // The docs show the local server's address (http://127.0.0.1:7420) on purpose.
          errorOnLocalLinks: false,
        }),
      ],
      sidebar: [
        {
          label: 'Why Axle',
          items: [
            'why-axle',
            { label: 'Use cases', items: [
              { label: 'Overview', slug: 'use-cases' },
              'use-cases/one-repo-two-vendors',
              'use-cases/across-machines',
              'use-cases/remote-chat',
              'use-cases/pr-pipeline',
              'use-cases/plan-gate',
              'use-cases/cross-repo-requests',
              'use-cases/overnight-autonomy',
            ] },
            'case-study-axle-builds-axle',
            'demo',
            'when-not-to-use',
          ],
        },
        { label: 'Start here', items: ['getting-started', 'cli', 'concepts'] },
        {
          label: 'Use',
          items: [
            'mcp-tools',
            'roadmaps',
            'specs',
            'web-ui',
            'fleets',
            'delivery',
            'guardrails',
            'task-sources',
            'process-metrics',
          ],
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
