import test from 'node:test'
import assert from 'node:assert/strict'
import { buildRegionTree } from './regionTree.ts'

test('regions nest under nearest reported parent and channels use civil code', () => {
  const regions = [{regionId:'340201',name:'东区'}, {regionId:'34',name:'省'}, {regionId:'3402',name:'市'}, {regionId:'34020201',name:'基层'}]
  const channels = [{channelId:'camera-a',name:'东门',civilCode:'340201'}, {channelId:'camera-b',name:'其他',civilCode:'990101'}, {channelId:'device-a',name:'设备',civilCode:'340201'}]
  const tree = buildRegionTree(regions, channels, 'device-a')
  const city = tree[0].children[0]
  assert.equal(tree[0].key, 'region:34')
  assert.equal(city.key, 'region:3402')
  const east = city.children.find(node => node.key === 'region:340201')
  assert.deepEqual(east.children.map(node => node.key), ['channel:camera-a', 'device:device-a'])
  assert.equal(city.children.find(node => node.key === 'region:34020201').label, '基层 (34020201)')
  assert.equal(tree[1].key, 'unassigned')
  assert.equal(tree[1].children[0].key, 'channel:camera-b')
})

test('unmatched and incomplete inputs do not invent region ownership', () => {
  const tree = buildRegionTree([{regionId:'34020101',name:'基层'}], [{channelId:'a',civilCode:'340201'}], 'device')
  assert.equal(tree[0].key, 'region:34020101')
  assert.equal(tree[0].children.length, 0)
  assert.equal(tree[1].key, 'unassigned')
})

test('visible catalog retains the device itself while excluding region entries', async () => {
  const { visibleCatalogChannels } = await import('./regionTree.ts')
  const rows = [{channelId:'34020000001320000001'}, {channelId:'34020000001310000001'}, {channelId:'340201'}, {channelId:'legacy-region'}]
  assert.deepEqual(visibleCatalogChannels(rows, [{regionId:'legacy-region',name:'区域'}]).map(row => row.channelId), ['34020000001320000001', '34020000001310000001'])
})
