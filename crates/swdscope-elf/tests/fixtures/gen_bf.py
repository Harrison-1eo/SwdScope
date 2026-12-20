import random
random.seed(20261218)
types=[('uint8_t',8,False),('uint16_t',16,False),('uint32_t',32,False),('uint64_t',64,False),('int8_t',8,True),('int16_t',16,True),('int32_t',32,True),('int64_t',64,True)]
lines=['#include <stdint.h>','#include <stdio.h>']
structs=[]
vals={}
for si in range(40):
    packed = (si % 2 == 0)
    n=random.randint(5,11)
    lines.append(('struct __attribute__((packed)) ' if packed else 'struct ')+f'S{si} {{')
    fs=[]
    for fi in range(n):
        tn,bits,signed=random.choice(types)
        w=random.randint(1,bits)
        if signed and w==64: w=63
        name=f'f{fi}'
        lines.append(f'  {tn} {name}:{w};')
        if signed:
            lo=-(1<<(w-1)); hi=(1<<(w-1))-1
            if lo<=-1234567<=hi: v=-1234567
            elif lo<=-1<=hi: v=-1
            else: v=0
        else:
            v=(0x9E3779B97F4A7C15 ^ (si*131+fi*17)) & ((1<<w)-1)
        vals[f'g{si}.{name}']=v
        fs.append((name,bits,signed,v))
    lines.append(f'}};')
    lines.append(f'struct S{si} g{si} = {{' + ', '.join(f'.{name}={v}' for name,bits,signed,v in fs) + '};')
structs.append(fs)
lines.append('int main(void) {')
for k,v in vals.items():
    lines.append(f'  printf("{k}=%lld\\n", (long long){k});')
lines.append('  return 0; }')
open('bf_fuzz.c','w').write('\n'.join(lines)+'\n')
print('generated fields',len(vals))
