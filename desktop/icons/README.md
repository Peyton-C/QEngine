# Sidebar icons
QEngine uses [Material Design Icons 7.4.47](https://registry.npmjs.org/@mdi/font/-/font-7.4.47.tgz) by Pictogrammers. The bundled font contains only the sidebar glyphs. See [LICENSE](LICENSE) and [Apache 2.0](Apache-2.0.txt).

From the extracted package, generate the subset with FontTools.

```sh
uvx --from fonttools pyftsubset fonts/materialdesignicons-webfont.ttf --unicodes=F0EC2,F0570,F02C4,F0370,F0456,F0AA5,F0625,F06FD,F040A,F04DB --output-file=sidebar.ttf
```
