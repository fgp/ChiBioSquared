"""Minimal static SVG line/bar charts with stacked panels sharing the x axis."""
import math
BLUE,ORANGE,AQUA='#257de0','#f47230','#00b894'
TEXT,TEXT2,GRID,DOSE='#191919','#666666','#e6e6e6','#9c9c9c'
FONT='font-family="Helvetica, Arial, sans-serif"'
def nice_ticks(lo,hi,n=5):
    span=hi-lo; raw=span/n; mag=10**math.floor(math.log10(raw))
    step=min((s*mag for s in (1,2,2.5,5,10) if s*mag>=raw))
    t=math.ceil(lo/step)*step; out=[]
    while t<=hi+1e-9: out.append(round(t,10)); t+=step
    return out
def fmt(v):
    return ('%g'%round(v,3)).replace('-','−')
class Figure:
    def __init__(self,width,title,subtitle,xlabel,xlim,note=None):
        self.W=width; self.title=title; self.sub=subtitle; self.xlabel=xlabel; self.xlim=xlim
        self.panels=[]; self.note=note
    def panel(self,height,ylabel,ylim,yticks=None):
        p=dict(h=height,ylabel=ylabel,ylim=ylim,yticks=yticks,items=[],labels=[],hlines=[])
        self.panels.append(p); return p
    def render(self,path):
        L,R=64,150; top=58; gap=26; bottom=46
        H=top+sum(p['h'] for p in self.panels)+gap*(len(self.panels)-1)+bottom+(18 if self.note else 0)
        W=self.W; pw=W-L-R
        x0,x1=self.xlim
        X=lambda x:L+(x-x0)/(x1-x0)*pw
        s=[f'<svg xmlns="http://www.w3.org/2000/svg" width="{W}" height="{H}" viewBox="0 0 {W} {H}" {FONT}>',
           f'<rect width="{W}" height="{H}" fill="#ffffff"/>',
           f'<text x="{L}" y="22" font-size="15" font-weight="bold" fill="{TEXT}">{self.title}</text>',
           f'<text x="{L}" y="40" font-size="12" fill="{TEXT2}">{self.sub}</text>']
        y=top
        for i,p in enumerate(self.panels):
            lo,hi=p['ylim']; h=p['h']
            Y=lambda v,lo=lo,hi=hi,y=y,h=h: y+h-(v-lo)/(hi-lo)*h
            ticks=p['yticks'] or nice_ticks(lo,hi,4)
            for t in ticks:
                s.append(f'<line x1="{L}" x2="{L+pw}" y1="{Y(t):.1f}" y2="{Y(t):.1f}" stroke="{GRID}" stroke-width="1"/>')
                s.append(f'<text x="{L-6}" y="{Y(t)+4:.1f}" font-size="11" text-anchor="end" fill="{TEXT2}">{fmt(t)}</text>')
            s.append(f'<text x="14" y="{y+h/2:.1f}" font-size="11" fill="{TEXT2}" transform="rotate(-90 14 {y+h/2:.1f})" text-anchor="middle">{p["ylabel"]}</text>')
            for v,lab in p['hlines']:
                s.append(f'<line x1="{L}" x2="{L+pw}" y1="{Y(v):.1f}" y2="{Y(v):.1f}" stroke="{TEXT2}" stroke-width="1" stroke-dasharray="4 3"/>')
                if lab: s.append(f'<text x="{L+pw+6}" y="{Y(v)+4:.1f}" font-size="11" fill="{TEXT2}">{lab}</text>')
            s.append(f'<g clip-path="url(#c{i})">')
            s.append(f'<clipPath id="c{i}"><rect x="{L}" y="{y-1}" width="{pw}" height="{h+2}"/></clipPath>')
            for it in p['items']:
                if it['kind']=='line':
                    pts=[(X(a),Y(b)) for a,b in it['data'] if b==b]
                    if not pts: continue
                    d='M'+' L'.join(f'{a:.1f},{b:.1f}' for a,b in pts)
                    dash=' stroke-dasharray="5 3"' if it.get('dash') else ''
                    s.append(f'<path d="{d}" fill="none" stroke="{it["color"]}" stroke-width="{it.get("w",2)}" stroke-linejoin="round"{dash}/>')
                elif it['kind']=='bars':
                    bw=max(it.get('bw_px',2),1)
                    for a,b in it['data']:
                        s.append(f'<rect x="{X(a)-bw/2:.1f}" y="{Y(b):.1f}" width="{bw}" height="{max(Y(lo)-Y(b),0):.1f}" fill="{it["color"]}" rx="1"/>')
                elif it['kind']=='dots':
                    for a,b in it['data']:
                        if b==b: s.append(f'<circle cx="{X(a):.1f}" cy="{Y(b):.1f}" r="{it.get("r",2)}" fill="{it["color"]}"/>')
            s.append('</g>')
            # direct labels at the right edge, nudged apart
            labs=sorted(p['labels'],key=lambda l:Y(l[0]))
            last=-1e9
            for v,text,color in labs:
                yy=max(Y(v)+4,last+14); last=yy
                s.append(f'<line x1="{L+pw+2}" x2="{L+pw+12}" y1="{yy-4:.1f}" y2="{yy-4:.1f}" stroke="{color}" stroke-width="3"/>')
                s.append(f'<text x="{L+pw+16}" y="{yy:.1f}" font-size="11" fill="{TEXT}">{text}</text>')
            s.append(f'<line x1="{L}" x2="{L+pw}" y1="{y+h}" y2="{y+h}" stroke="{TEXT2}" stroke-width="1"/>')
            if i==len(self.panels)-1:
                for t in nice_ticks(x0,x1,8):
                    s.append(f'<line x1="{X(t):.1f}" x2="{X(t):.1f}" y1="{y+h}" y2="{y+h+4}" stroke="{TEXT2}"/>')
                    s.append(f'<text x="{X(t):.1f}" y="{y+h+17}" font-size="11" text-anchor="middle" fill="{TEXT2}">{fmt(t)}</text>')
                s.append(f'<text x="{L+pw/2}" y="{y+h+34}" font-size="11" text-anchor="middle" fill="{TEXT2}">{self.xlabel}</text>')
            y+=h+gap
        if self.note:
            s.append(f'<text x="{L}" y="{H-8}" font-size="11" fill="{TEXT2}">{self.note}</text>')
        s.append('</svg>')
        open(path,'w').write('\n'.join(s))
