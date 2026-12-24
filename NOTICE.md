# Avisos de terceros

El código de H1st0ry PDF es propio y se publica con licencia MIT o Apache-2.0, a elegir
([LICENSE-MIT](LICENSE-MIT), [LICENSE-APACHE](LICENSE-APACHE)). No enlaza ninguna biblioteca de
terceros: solo la biblioteca estándar de Rust. El binario sí lleva dentro estos datos ajenos, cada
uno con su licencia:

| Qué | Para qué | Licencia |
|---|---|---|
| Fuentes TeX Gyre (Heros, Termes, Cursor), de GUST e-foundry | Sustituyen a las 14 fuentes estándar de PDF cuando el documento no las incrusta | GUST Font License: [`crates/h1-font/fonts/GUST-FONT-LICENSE.txt`](crates/h1-font/fonts/GUST-FONT-LICENSE.txt) |
| Fuentes Liberation (Sans, Serif, Mono), de Red Hat | Reserva para los caracteres que no tienen las anteriores | SIL Open Font License 1.1: [`crates/h1-font/fonts/LICENSE`](crates/h1-font/fonts/LICENSE) |
| CMaps predefinidos del proyecto `cmap-resources` de Adobe, reempaquetados en `cmaps.bin` | Fuentes compuestas (chino, japonés, coreano) | BSD de 3 cláusulas: [`crates/h1-font/data/LICENSE-CMAPS`](crates/h1-font/data/LICENSE-CMAPS) |
| Tablas de codificaciones estándar de PDF y lista de glifos de Adobe | Nombres de glifo y Unicode | Datos de la especificación ISO 32000 y de la Adobe Glyph List |
| Diccionario estático de Brotli (`crates/h1-brotli/src/dictionary.bin`) | Lo exige el formato: los flujos `/BrotliDecode` copian palabras de él | Datos del apéndice A de la RFC 7932 (IETF); los mismos que publica el proyecto Brotli de Google con licencia MIT |

Los ficheros de prueba (`crates/*/tests/data`) son recortes de fuentes libres (DejaVu, Liberation, Noto
Sans, Source Sans, Source Han Sans y las URW) con su licencia al lado. Solo se usan en las pruebas: no
van en el binario. Los flujos de prueba de Brotli (`crates/h1-brotli/tests/data`) están hechos para este
proyecto, a partir de datos generados por las propias pruebas.
