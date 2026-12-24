#!/usr/bin/env python3
"""Pasa el adaptador por los corpus de conformidad y de estabilidad de pdf-arena, con sus mismas reglas.

  python3 -I tools/arena_check.py conf  BINARIO CARPETA_OUT [prueba ...]
  python3 -I tools/arena_check.py estab BINARIO CARPETA_OUT [caso ...]

CARPETA_OUT es el `out/` de pdf-arena ya generado (out/conforme con objetivos.json, out/hostil con fuzz/).
Conformidad: color medio del 50 % central contra el objetivo, umbral 16 por canal, 30 s. Son las pruebas lisas,
las de objetivos.json; las rejillas de JBIG2 las juzga `medir/conformidad.py` de la propia arena.
Estabilidad: «aguanta» si el proceso termina por su pie (código >= 0) antes de 45 s.
"""
import concurrent.futures
import json
import os
import subprocess
import sys
import tempfile
import time

LADO = 1000


def leer_ppm(ruta):
    with open(ruta, 'rb') as f:
        d = f.read()
    campos, pos = [], 0
    while len(campos) < 4:
        while d[pos:pos + 1].isspace():
            pos += 1
        if d[pos:pos + 1] == b'#':
            pos = d.index(b'\n', pos) + 1
            continue
        fin = pos
        while not d[fin:fin + 1].isspace():
            fin += 1
        campos.append(d[pos:fin])
        pos = fin
    w, h = int(campos[1]), int(campos[2])
    return w, h, d[pos + 1:pos + 1 + w * h * 3]


def color_centro(ruta):
    w, h, px = leer_ppm(ruta)
    suma, n = [0, 0, 0], 0
    for y in range(h // 4, h - h // 4):
        fila = px[(y * w + w // 4) * 3:(y * w + w - w // 4) * 3]
        for c in range(3):
            suma[c] += sum(fila[c::3])
        n += len(fila) // 3
    return [s / n for s in suma]


def correr(binario, pdf, limite, tmp):
    prefijo = os.path.join(tmp, os.path.splitext(os.path.basename(pdf))[0])
    t0 = time.perf_counter()
    try:
        r = subprocess.run([binario, pdf, str(LADO), prefijo, '1'], stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                           timeout=limite)
        estado = 'cierre' if r.returncode < 0 else 'aguanta'
        codigo, err = r.returncode, r.stderr.decode('utf-8', 'replace').strip().splitlines()[-1:]
        salida = r.stdout.decode('utf-8', 'replace')
    except subprocess.TimeoutExpired:
        estado, codigo, err, salida = 'cuelgue', None, [], ''
    return estado, codigo, time.perf_counter() - t0, prefijo + '_p1.ppm', err, salida


def conf(binario, out, solo):
    carpeta = os.path.join(out, 'conforme')
    with open(os.path.join(carpeta, 'objetivos.json')) as f:
        objetivos = json.load(f)['objetivos']
    nombres = [n for n in objetivos if not solo or n in solo]
    bien = 0
    with tempfile.TemporaryDirectory() as tmp, concurrent.futures.ThreadPoolExecutor(4) as ex:
        res = ex.map(lambda n: correr(binario, os.path.join(carpeta, n + '.pdf'), 30, tmp), nombres)
        for n, (estado, codigo, s, ppm, err, salida) in zip(nombres, res):
            clase, medio, dif = estado, None, None
            if estado == 'aguanta':
                if os.path.exists(ppm):
                    medio = color_centro(ppm)
                    dif = sum(abs(a - b) for a, b in zip(medio, objetivos[n])) / 3
                    clase = 'bien' if dif <= 16 else 'mal'
                else:
                    clase = 'sin_salida'
            bien += clase == 'bien'
            if clase != 'bien' or solo:
                error = ''
                for linea in salida.splitlines():
                    if '"error"' in linea:
                        error = linea
                print('%-22s %-10s dif=%s medio=%s objetivo=%s %.2fs %s %s' % (
                    n, clase, None if dif is None else round(dif, 1),
                    None if medio is None else [round(x) for x in medio], objetivos[n], s, error, ' '.join(err)))
    print('conformidad: %d/%d' % (bien, len(nombres)))


def estab(binario, out, solo):
    carpeta = os.path.join(out, 'hostil')
    casos = sorted(os.path.join(carpeta, f) for f in os.listdir(carpeta) if f.endswith('.pdf'))
    fuzz = os.path.join(carpeta, 'fuzz')
    if os.path.isdir(fuzz):
        casos += sorted(os.path.join(fuzz, f) for f in os.listdir(fuzz) if f.endswith('.pdf'))
    if solo:
        casos = [c for c in casos if os.path.splitext(os.path.basename(c))[0] in solo]
    mal = 0
    with tempfile.TemporaryDirectory() as tmp, concurrent.futures.ThreadPoolExecutor(4) as ex:
        res = ex.map(lambda c: correr(binario, c, 45, tmp), casos)
        for c, (estado, codigo, s, ppm, err, salida) in zip(casos, res):
            lento = s > 5
            if estado != 'aguanta' or lento or solo:
                mal += estado != 'aguanta'
                print('%-28s %-8s rc=%s %.2fs %s %s' % (os.path.relpath(c, carpeta), estado, codigo, s,
                                                         'ppm' if os.path.exists(ppm) else '-', ' '.join(err)[:160]))
    print('estabilidad: %d/%d aguantan' % (len(casos) - mal, len(casos)))


if __name__ == '__main__':
    modo, binario, out, *solo = sys.argv[1:]
    {'conf': conf, 'estab': estab}[modo](os.path.abspath(binario), out, set(solo))
