# Safari para Linux

Un navegador web ligero inspirado en Safari para el escritorio Linux, construido con
**Rust**, **GTK3** y **WebKit2GTK** — el mismo motor que usa Safari.

![Safari para Linux — página de inicio](docs/screenshot.png)

## Características

- **Navegación por pestañas** reordenables, con barra de direcciones centrada y
  búsqueda/URL inteligente.
- **Privacidad integrada**
  - Prevención de Rastreo Inteligente (ITP)
  - Bloqueo de cookies de terceros
  - Eliminación de rastreadores de las direcciones (`utm_*`, `fbclid`, `gclid`, …)
  - Actualización automática de HTTP a HTTPS
  - Reporte de Privacidad
- **Navegación privada** — sesiones efímeras que no dejan rastro.
- **Perfiles** — cookies, historial y caché aislados por perfil.
- **Grupos de pestañas** — con nombre, persistentes entre sesiones.
- **Lecturas** — lista de lectura local y persistente.
- **Página de inicio personalizable** — fondos, favoritos y panel de ajustes.

## Requisitos

- [Rust](https://www.rust-lang.org/) (edición 2021)
- Bibliotecas de desarrollo de GTK3 y WebKit2GTK 4.1:

```bash
sudo apt install libgtk-3-dev libwebkit2gtk-4.1-dev
```

## Compilar y ejecutar

```bash
cargo build --release
./target/release/safari-browser
```

## Instalar como paquete `.deb`

```bash
packaging/build-deb.sh
sudo apt install ./dist/safari-browser_0.1.0_amd64.deb
```

También puedes descargar el `.deb` ya compilado desde la pestaña **Releases**.

## Atajos de teclado

| Atajo          | Acción                       |
| -------------- | ---------------------------- |
| `Ctrl+T`       | Nueva pestaña                |
| `Ctrl+Shift+N` | Nueva pestaña privada        |
| `Ctrl+W`       | Cerrar pestaña               |
| `Ctrl+L`       | Ir a la barra de direcciones |
| `Ctrl+R`       | Recargar                     |
| `Ctrl+D`       | Agregar a Lecturas           |

## Tecnología

- [gtk-rs](https://gtk-rs.org/) — bindings de GTK3 para Rust
- [webkit2gtk](https://crates.io/crates/webkit2gtk) — motor WebKit (WebKit2GTK 4.1)

## Licencia

MIT
