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
| Lista de glifos de Adobe (`GLYPH_LIST` y `DINGBATS` en [`crates/h1-font/src/data.rs`](crates/h1-font/src/data.rs)), generadas por [`tools/gen_fontdata.py`](tools/gen_fontdata.py) desde `glyphlist.txt` y `zapfdingbats.txt` (`adobe-type-tools/agl-aglfn`) | Nombres de glifo y Unicode | BSD de 3 cláusulas (Adobe); véase el texto completo más abajo |
| Tablas de codificaciones estándar de PDF (`STANDARD`, `WIN_ANSI`, `MAC_ROMAN`, `MAC_EXPERT`, `SYMBOL`, `ZAPF_DINGBATS` en [`crates/h1-font/src/data.rs`](crates/h1-font/src/data.rs)), generadas por [`tools/gen_fontdata.py`](tools/gen_fontdata.py) | Nombres de glifo por código | Datos de la especificación ISO 32000-1 (anexo D) y tablas de correspondencia de Unicode Consortium (`MAPPINGS/VENDORS/{ADOBE,APPLE,MICSFT}`) y `aglfn.txt` de Adobe; véanse los avisos más abajo |
| Diccionario estático de Brotli (`crates/h1-brotli/src/dictionary.bin`) | Lo exige el formato: los flujos `/BrotliDecode` copian palabras de él | Datos del apéndice A de la RFC 7932 (IETF); los mismos que publica el proyecto Brotli de Google con licencia MIT |

Los ficheros de prueba (`crates/*/tests/data`) son recortes de fuentes libres (DejaVu, Liberation, Noto
Sans, Source Sans, Source Han Sans y las URW) con su licencia al lado. Solo se usan en las pruebas: no
van en el binario. Los flujos de prueba de Brotli (`crates/h1-brotli/tests/data`) están hechos para este
proyecto, a partir de datos generados por las propias pruebas.

## Adobe Glyph List (BSD-3-Clause)

Las tablas `GLYPH_LIST` y `DINGBATS` de [`crates/h1-font/src/data.rs`](crates/h1-font/src/data.rs) se
generan con [`tools/gen_fontdata.py`](tools/gen_fontdata.py) a partir de `glyphlist.txt` (Adobe Glyph
List 2.0), `zapfdingbats.txt` (ITC Zapf Dingbats Glyph List 2.0) y `aglfn.txt` del repositorio
<https://github.com/adobe-type-tools/agl-aglfn>. Su licencia (BSD-3-Clause, `LICENSE.md` del
repositorio y cabecera de los ficheros de datos):

```text
Copyright 2002-2019 Adobe (http://www.adobe.com/).

Redistribution and use in source and binary forms, with or without
modification, are permitted provided that the following conditions are
met:

Redistributions of source code must retain the above copyright notice,
this list of conditions and the following disclaimer.

Redistributions in binary form must reproduce the above copyright
notice, this list of conditions and the following disclaimer in the
documentation and/or other materials provided with the distribution.

Neither the name of Adobe nor the names of its contributors may be
used to endorse or promote products derived from this software without
specific prior written permission.

THIS SOFTWARE IS PROVIDED BY THE COPYRIGHT HOLDERS AND CONTRIBUTORS
"AS IS" AND ANY EXPRESS OR IMPLIED WARRANTIES, INCLUDING, BUT NOT
LIMITED TO, THE IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS FOR
A PARTICULAR PURPOSE ARE DISCLAIMED. IN NO EVENT SHALL THE COPYRIGHT
HOLDER OR CONTRIBUTORS BE LIABLE FOR ANY DIRECT, INDIRECT, INCIDENTAL,
SPECIAL, EXEMPLARY, OR CONSEQUENTIAL DAMAGES (INCLUDING, BUT NOT
LIMITED TO, PROCUREMENT OF SUBSTITUTE GOODS OR SERVICES; LOSS OF USE,
DATA, OR PROFITS; OR BUSINESS INTERRUPTION) HOWEVER CAUSED AND ON ANY
THEORY OF LIABILITY, WHETHER IN CONTRACT, STRICT LIABILITY, OR TORT
(INCLUDING NEGLIGENCE OR OTHERWISE) ARISING IN ANY WAY OUT OF THE USE
OF THIS SOFTWARE, EVEN IF ADVISED OF THE POSSIBILITY OF SUCH DAMAGE.
```

## Tablas de correspondencia de Unicode Consortium

Para regenerar las codificaciones estándar de PDF en [`crates/h1-font/src/data.rs`](crates/h1-font/src/data.rs)
(`STANDARD`, `WIN_ANSI`, `MAC_ROMAN`, `SYMBOL`, `ZAPF_DINGBATS`), [`tools/gen_fontdata.py`](tools/gen_fontdata.py)
lee los ficheros de datos de <https://www.unicode.org/Public/MAPPINGS/VENDORS/> (`ADOBE/stdenc.txt`,
`ADOBE/symbol.txt`, `ADOBE/zdingbat.txt`, `APPLE/ROMAN.TXT`, `MICSFT/WINDOWS/CP1252.TXT`) y aplica las
reglas de ISO 32000-1, anexo D (`MAC_EXPERT` procede directamente de los hechos del anexo D.4). Aviso
de Unicode, Inc. en `ADOBE/{stdenc,symbol,zdingbat}.txt`:

```text
Copyright (c) 1991-2011 Unicode, Inc. All Rights reserved.

This file is provided as-is by Unicode, Inc. (The Unicode Consortium). No
claims are made as to fitness for any particular purpose. No warranties of
any kind are expressed or implied. The recipient agrees to determine
applicability of information provided. If this file has been provided on
magnetic media by Unicode, Inc., the sole remedy for any claim will be
exchange of defective media within 90 days of receipt.

Unicode, Inc. hereby grants the right to freely use the information
supplied in this file in the creation of products supporting the
Unicode Standard, and to make copies of this file in any form for
internal or external distribution as long as this notice remains
attached.
```
