# PGArbor site

A standalone [Zola](https://www.getzola.org/) project, deployed to GitHub Pages by
`.github/workflows/pages.yml`. No theme, package manager or JavaScript framework.

```sh
zola --root site serve    # CI uses 0.23.6
zola --root site check
```

The browser demo is `demo/web/` built by `demo/build.sh`; the workflow copies it to `/demo/`.

Compatibility numbers in `content/docs/compatibility.md` come from one CI run of the embedded corpus
gate. When you update them, update the commit and run link too (and the landing page).
