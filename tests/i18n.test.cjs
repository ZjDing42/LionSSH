'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const vm = require('node:vm');
const test = require('node:test');
const ts = require('typescript');
const { computed } = require('vue');

function loadI18n(locale, saved = null) {
  const values = new Map(saved ? [['lion-language', saved]] : []);
  const document = { documentElement: { lang: '' }, title: '', querySelector: () => null };
  const cache = new Map();
  function load(file) {
    if (cache.has(file)) return cache.get(file);
    const result = {};
    cache.set(file, result);
    const compiled = ts.transpileModule(fs.readFileSync(file, 'utf8'), { compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2022 } }).outputText;
    const context = { exports: result, navigator: { language: locale }, document, localStorage: { getItem: key => values.get(key) ?? null, setItem: (key, value) => values.set(key, value) }, require: name => name.startsWith('.') ? load(path.resolve(path.dirname(file), `${name}.ts`)) : require(name) };
    vm.runInNewContext(compiled, context, { filename: file });
    return result;
  }
  return { ...load(path.resolve(__dirname, '../src/i18n.ts')), values, document };
}

test('Chinese system locales resolve to Chinese and all other locales to English', () => {
  const i18n = loadI18n('en-US');
  for (const locale of ['zh', 'zh-CN', 'zh-TW', 'zh-Hant-HK', 'zh_CN.UTF-8']) assert.equal(i18n.resolveLanguage('system', locale), 'zh', locale);
  for (const locale of ['en', 'en-US', 'fr-FR', 'ja-JP', 'C', '', 'zho']) assert.equal(i18n.resolveLanguage('system', locale), 'en', locale);
  assert.equal(i18n.resolveLanguage('en', 'zh-CN'), 'en');
  assert.equal(i18n.resolveLanguage('zh', 'en-US'), 'zh');
});

test('manual preference survives startup and switching updates reactive UI and document language', () => {
  const i18n = loadI18n('zh-CN', 'en');
  const label = computed(() => i18n.t('添加设备'));
  assert.equal(label.value, 'Add device');
  assert.equal(i18n.document.documentElement.lang, 'en');
  i18n.applyLanguage({ preference: 'zh', resolved: 'zh' });
  assert.equal(label.value, '添加设备');
  assert.equal(i18n.document.documentElement.lang, 'zh-CN');
  assert.equal(i18n.values.get('lion-language'), 'zh');
  i18n.applyLanguage({ preference: 'system', resolved: 'zh' });
  assert.equal(i18n.values.get('lion-language'), 'system');
  assert.equal(loadI18n('fr-FR', 'system').language.value.resolved, 'en');
});

test('interpolation preserves user values and translates app-owned terminal errors only', () => {
  const i18n = loadI18n('en-US');
  const name = '我的服务器 $1 {name}';
  assert.equal(i18n.t('编辑隧道 {0}', { 0: name }), `Edit tunnel ${name}`);
  assert.equal(i18n.t('刷新'), 'Refresh');
  assert.equal(i18n.message(`复制失败：${name}`), `Copy failed: ${name}`);
  assert.equal(i18n.message(name), name);
  assert.equal(i18n.t('终端 {number}', { number: 3 }), 'Terminal 3');
});

test('appearance settings and preset names are available in Chinese and English', () => {
  const i18n = loadI18n('en-US');
  const labels = {
    外观: 'Appearance', 明暗模式: 'Display mode', 外观主题: 'Skin',
    晴光霜璃: 'Classic Frost', 静谧石板: 'Matte Slate', 当前使用: 'In use',
    自定义背景图: 'Custom background', 不透明度: 'Opacity', 移除背景图: 'Remove background',
  };
  for (const [source, english] of Object.entries(labels)) assert.equal(i18n.t(source), english);
  assert.equal(i18n.message('背景图片格式无效'), 'Invalid background image format');
  i18n.applyLanguage({ preference: 'zh', resolved: 'zh' });
  for (const source of Object.keys(labels)) assert.equal(i18n.t(source), source);
});

test('SSH import, Agent, host policy and GPU scope use both languages', () => {
  const i18n = loadI18n('en-US');
  const values = { '自动尝试 SSH Agent、证书和本地密钥。': 'Try SSH Agent, certificates and local keys automatically.', 'SSH 配置文件': 'SSH config file', '自动 / Agent': 'Auto / Agent',
    '主机指纹策略': 'Host key policy', '与本地文件同步': 'Sync with local file',
    '个人进程': 'My processes', '作业显卡': 'Job GPUs' };
  for (const [zh,en] of Object.entries(values)) assert.equal(i18n.t(zh),en);
  assert.equal(i18n.t('作业显卡采样不完整，已检查 {done}/{total} 个作业', { done: 9, total: 10 }), 'Incomplete GPU sample. Checked 9/10 jobs.');
  i18n.applyLanguage({ preference:'zh', resolved:'zh' });
  for (const zh of Object.keys(values)) assert.equal(i18n.t(zh),zh);
});
