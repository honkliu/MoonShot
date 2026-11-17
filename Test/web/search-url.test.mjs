import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { test } from 'node:test';
import { fileURLToPath } from 'node:url';
import { runInNewContext } from 'node:vm';

const source=readFileSync(resolve(dirname(fileURLToPath(import.meta.url)),
  '..','..','Service','web','app.js'),'utf8');

function loadPortal(search){
  const elements=new Map(),requests=[];
  const element=selector=>{
    if(!elements.has(selector)){
      const listeners=new Map(),classes=new Set();
      elements.set(selector,{
        value:selector==='#mode'?'text':'',
        classList:{add:name=>classes.add(name),contains:name=>classes.has(name)},
        addEventListener(name,handler){listeners.set(name,handler)},
        requestSubmit(){listeners.get('submit')?.({preventDefault(){}})},
        replaceChildren(){},
      });
    }
    return elements.get(selector);
  };
  runInNewContext(source,{
    document:{querySelector:element},
    window:{addEventListener(){}},
    location:{search},
    URLSearchParams,
    async fetch(url,options){
      requests.push({url,...options,body:JSON.parse(options.body)});
      return {ok:true,json:async()=>({
        results:[],returned:0,took_ms:1,has_more:false,next_offset:null,
      })};
    },
  });
  return {element,requests};
}

test('a URL query submits one text search through the existing form',()=>{
  const query='  moonshot + search & "documents" / 中文  ';
  const {element,requests}=loadPortal('?q='+encodeURIComponent(query));
  assert.equal(element('#query').value,query);
  assert.equal(element('#workspace').classList.contains('searched'),true);
  assert.equal(requests.length,1);
  assert.equal(requests[0].url,'/v1/search');
  assert.equal(requests[0].method,'POST');
  assert.equal(requests[0].headers['Content-Type'],'application/json');
  assert.deepEqual(requests[0].body,{
    mode:'text',query:query.trim(),offset:0,limit:20,
  });
});

test('missing and blank URL queries do not start a search',()=>{
  for(const search of ['','?q=','?q=%20%20','?other=moonshot']){
    const {element,requests}=loadPortal(search);
    assert.equal(requests.length,0,search);
    assert.equal(element('#workspace').classList.contains('searched'),false,search);
  }
});

test('manual submission still works without a URL query',()=>{
  const {element,requests}=loadPortal('');
  element('#query').value='manual search';
  element('#mode').value='hybrid';
  element('#search-form').requestSubmit();
  assert.equal(requests.length,1);
  assert.deepEqual(requests[0].body,{
    mode:'hybrid',query:'manual search',offset:0,limit:20,
  });
});
