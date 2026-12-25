# Entrada en pdf-arena

Lo que lleva el PR a [pdf-arena](https://github.com/devruso-php-caca/pdf-arena) para medir H1st0ry
PDF. El binario `h1st0ry` ya es el adaptador (protocolo `estandar`), así que no hay nada que copiar a
`medir/adaptadores/`: Cargo baja el motor de este repositorio en una etiqueta fija y lo compila.

El repositorio es público y la etiqueta que se mide es `v0.1.6`: Cargo lo baja sin credenciales desde
la máquina de la arena.

## 1. La ficha: `medir/contrincantes/h1st0ry.json`

El fichero [`h1st0ry.json`](h1st0ry.json) de esta carpeta.

## 2. La receta, en `compilar()` de `medir/arena.py`

Dentro del bloque `if cargo:`, junto a las de los demás motores en Rust:

```python
        # H1st0ry PDF: motor propio en Rust sin dependencias; su binario `h1st0ry` ya es el adaptador.
        dir_h1st0ry = os.path.join(LECT, 'h1st0ry')
        trabajos.append(('h1st0ry', ['sh', '-c', shlex.join([
            'env', f'CARGO_HOME={os.path.join(LECT, "rust", "cargo")}',
            f'RUSTC={os.path.join(os.path.dirname(cargo), "rustc")}', cargo, 'install',
            '--git', 'https://github.com/felipe9962/h1st0ry-pdf.git', '--tag', H1ST0RY_TAG,
            '--locked', '--force', '--root', dir_h1st0ry, '--bin', 'h1st0ry', 'h1st0ry']) + ' && ' +
            shlex.join(['cp', os.path.join(dir_h1st0ry, 'bin', 'h1st0ry'), os.path.join(BIN, 'h1st0ry')])]))
```

y, con las demás constantes de versiones, `H1ST0RY_TAG = 'v0.1.6'`.

## 3. El párrafo de `TEXTO_LECTORES`

```
- **[H1st0ry PDF](https://github.com/felipe9962/h1st0ry-pdf)** (MIT o Apache-2.0): motor propio en Rust, escrito desde la especificación, sin MuPDF ni PDFium y sin dependencias (solo la biblioteca estándar): analizador, Deflate, intérprete, fuentes (Type 1, CFF, TrueType, Type 3), imágenes (JPEG, JPEG 2000, JBIG2, CCITT), color, sombreados, transparencia y rasterizador por área cubierta. Cargo lo descarga de su repositorio en la etiqueta fijada en `medir/arena.py` y lo compila; su binario `h1st0ry` ya es el adaptador. Dibuja con todos los núcleos: lee a trozos el contenido grande mientras dibuja, venga en un flujo o en miles, comprimido o no y también dentro de un formulario o de un grupo de transparencia, y reparte la página en bandas. Lo que queda muy por debajo del píxel (trazos, glifos, mosaicos) lo integra como tinta, también bajo recortes, uno o varios encadenados, dentro de grupos de transparencia, bajo máscaras suaves y con modos de mezcla; de un trazo fino, cada línea una sola vez aunque su path la repita. El borde que comparten dos figuras lo pinta de cada una en su parte del píxel. Compila las funciones PostScript (tipo 4) a un núcleo vectorial (NEON en ARM64, AVX2 en x86-64). Mide mientras dibuja cuántos bordes distintos caen en los mismos píxeles y, si son muchos, la repite a 4 × 4 y la reduce, salvo que el trabajo contado en el primer pase (no el reloj) diga que saldría demasiado cara; como red de seguridad, si los dos pases pasan de 40 s se queda con el primero. Los recortes encadenados no los calcula hasta que algo pinta dentro, y entonces resuelve la cadena entera sobre 8 × 8 muestras por píxel, también cuando lo que se pinta dentro deja ver lo de debajo o se mezcla con ello (cualquier opacidad y modo de mezcla, dentro de grupos, también knockout, y bajo máscaras suaves). Una máscara suave que lo deja pasar todo la quita. Las 14 fuentes estándar sin incrustar las dibuja con TeX Gyre, que lleva dentro; las demás que el documento no trae, con la del sistema si está instalada.
```

## Comprobarlo antes

Con el repositorio de la arena clonado y sus PDFs generados (`python3 generar.py todos --semilla N`):

```sh
cargo build --release
cd pdf-arena/medir
/ruta/a/h1st0ry ../out/singularidad_fractal.pdf 1008 /tmp/fractal 1
```

Y `tools/arena_check.py` de este repositorio pasa los corpus de conformidad (las pruebas lisas) y de
estabilidad de la arena con el binario que se le diga. Las rejillas de JBIG2 y las páginas corrientes se
miden con los programas de la arena (`medir/conformidad.py` y `medir/paginas_corrientes.py`), con el
binario copiado a `lectores/bin/h1st0ry`.
