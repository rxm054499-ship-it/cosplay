import json, datetime, collections
out = json.load(open('reports/bt_20261127.json', encoding='utf-8'))
orders = [o for o in out['orders'] if not o['reduce_only']]
print('non-reduce orders', len(orders))
for o in sorted(orders, key=lambda x: x['ts_ms']):
    dt = datetime.datetime.fromtimestamp(o['ts_ms']/1000)
    if dt.minute >= 30:
        print('OUTSIDE?', dt.strftime('%H:%M'), o['symbol'], o['side'], o['reason'], round(float(o['price']),4))
print('--- placements 30~46 ---')
for o in sorted(orders, key=lambda x: x['ts_ms']):
    dt = datetime.datetime.fromtimestamp(o['ts_ms']/1000)
    if 30 <= dt.minute <= 46:
        print(dt.strftime('%H:%M'), o['symbol'], o['side'], o['reason'], round(float(o['price']),4))
print('--- minute histogram ---')
c = collections.Counter(datetime.datetime.fromtimestamp(o['ts_ms']/1000).minute for o in orders)
print(sorted(c.items()))
