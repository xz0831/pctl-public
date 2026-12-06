"""Project actual App TestBackend cells and emitted PNG placements for review."""
from pathlib import Path
import html,json,re,sys
root=Path(sys.argv[1])
def color(value,fallback):
    nums=[int(n) for n in re.findall(r'\d+',value)]
    return '#%02x%02x%02x'%tuple(nums) if value.startswith('Rgb') and len(nums)==3 else fallback
for file in root.glob('*.json'):
    data=json.loads(file.read_text())
    if 'cells' not in data:continue
    w,h=data['width'],data['height'];svg=[f"<svg xmlns='http://www.w3.org/2000/svg' width='{w*10}' height='{h*22}'><g font-family='monospace' font-size='15'>"]
    for i,c in enumerate(data['cells']):
        x,y=i%w*10,i//w*22;fg,bg=color(c['fg'],'#2E2A22'),color(c['bg'],'#FDFBF6')
        if c['reversed']:fg,bg=bg,fg
        svg.append(f"<rect x='{x}' y='{y}' width='10' height='22' fill='{bg}'/><text x='{x}' y='{y+17}' fill='{fg}'>{html.escape(c['text'])}</text>")
    svg.append('</g>')
    for p in data['placements']:
        svg.append(f"<image x='{p['x']*10}' y='{p['y']*22}' width='{p['width']*10}' height='{p['height']*22}' href='data:image/png;base64,{data['png']}' preserveAspectRatio='none'/>")
    svg.append('</svg>');file.with_suffix('.svg').write_text(''.join(svg))
