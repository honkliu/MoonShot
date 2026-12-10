const $=selector=>document.querySelector(selector);
const form=$('#search-form'),queryInput=$('#query'),modeInput=$('#mode'),status=$('#status'),workspace=$('#workspace'),results=$('#results'),pagination=$('#pagination'),previous=$('#previous'),next=$('#next'),pageNumber=$('#page-number'),preview=$('#preview'),resizer=$('#preview-resizer'),mobilePaneToggle=$('#mobile-pane-toggle'),previewTitle=$('#preview-title'),documentContent=$('#document-content'),documentFrame=$('#document-frame'),openLink=$('#open-link'),recordJson=$('#record-json'),recordMd=$('#record-md');
let query='',mode='text',offset=0,nextOffset=null,loading=false;
let currentDocument=null,currentHit=null;

const titleFromPath=path=>{if(!path)return'Untitled document';const clean=path.replace(/[\\/]+$/,'');return clean.slice(Math.max(clean.lastIndexOf('/'),clean.lastIndexOf('\\'))+1)||path};
const parentFromPath=path=>{if(!path)return'';const clean=path.replace(/[\\/]+$/,'');const separator=Math.max(clean.lastIndexOf('/'),clean.lastIndexOf('\\'));return separator<0?clean:clean.slice(0,separator)};
const message=(text,error=false)=>{status.textContent=text;status.className=error?'error':''};

// Add another MIME type here to support a new document renderer.
const renderers=new Map([
  ['text/markdown',(content,target=documentContent,history=false)=>{
    if(!globalThis.marked||!globalThis.DOMPurify)return false;
    const math=[];
    content=content.replace(/\$\$[\s\S]*?\$\$|(?<!\\)\$(?!\$)[^$\n]+?\$|\\\[[\s\S]*?\\\]|\\\([\s\S]*?\\\)/g,value=>`MOONSHOTMATH${math.push(value)-1}TOKEN`);
    target.classList.add('markdown');
    target.innerHTML=DOMPurify.sanitize(marked.parse(content),history?{
      USE_PROFILES:{html:true},
      FORBID_TAGS:['style','img','audio','video','source','form','button','textarea','select'],
      FORBID_ATTR:['style','src','srcset','poster','action','formaction'],
    }:{});
    const walker=document.createTreeWalker(target,NodeFilter.SHOW_TEXT);
    while(walker.nextNode())walker.currentNode.nodeValue=walker.currentNode.nodeValue.replace(/MOONSHOTMATH(\d+)TOKEN/g,(_,index)=>math[index]);
    if(globalThis.renderMathInElement)renderMathInElement(target,{delimiters:[{left:'$$',right:'$$',display:true},{left:'\\[',right:'\\]',display:true},{left:'\\(',right:'\\)',display:false},{left:'$',right:'$',display:false}],throwOnError:false,strict:false});
    const diagrams=[...target.querySelectorAll('pre > code.language-mermaid')];
    if(globalThis.mermaid&&diagrams.length){mermaid.initialize({startOnLoad:false,securityLevel:'strict'});const nodes=diagrams.map(code=>code.parentElement);nodes.forEach((node,index)=>{node.className='mermaid';node.textContent=diagrams[index].textContent});mermaid.run({nodes,suppressErrors:true})}
    target.querySelectorAll('a').forEach(link=>{link.target='_blank';link.rel='noopener'});
    return true;
  }],
]);

function structuredDocument(body){
  if((body.content_type||'').split(';',1)[0]!=='application/json')return null;
  try{return {value:JSON.parse(body.content)}}catch{return null}
}

function renderStructuredDocument(body){
  const record=structuredDocument(body);
  if(!record)return false;
  documentContent.className='markdown structured-document';
  const append=(parent,tag,text)=>{
    const element=document.createElement(tag);
    if(text!=null)element.textContent=text;
    parent.append(element);
    return element;
  };
  const label=(parent,key)=>{append(parent,'span',key===''?'""':key).className='structured-key'};
  const fields=(parent,key,value)=>{
    if(value!==null&&typeof value==='object'){
      const entries=Object.entries(value),array=Array.isArray(value);
      const branch=append(parent,'details');branch.className='structured-branch';branch.open=true;
      const summary=append(branch,'summary');label(summary,key??'record');
      const count=`${entries.length} ${array?`item${entries.length===1?'':'s'}`:`propert${entries.length===1?'y':'ies'}`}`;
      append(summary,'span',array?`[${count}]`:`{${count}}`).className='structured-count';
      const children=append(branch,'div');children.className='structured-children';
      if(key!==null)children.dataset.field=key;
      for(const [name,item] of entries)fields(children,name,item);
      return;
    }
    const string=typeof value==='string';
    const content=append(parent,string?'section':'span');content.className='structured-value';
    content.dataset.type=value===null?'null':typeof value;
    if(key!==null)content.dataset.field=key;
    if(string){
      if(!renderers.get('text/markdown')(value,content,true)){
        content.classList.add('structured-plain');content.textContent=value;
      }
    }else content.textContent=String(value);
    const inline=!string||(value.length<=120&&!/[\r\n]/.test(value)&&
      (!content.children.length||(content.children.length===1&&content.firstElementChild.tagName==='P')));
    const row=append(parent,inline?'div':'details');row.className=inline?'structured-leaf':'structured-branch';
    if(inline){if(key!==null)label(row,key)}
    else{
      row.open=true;label(append(row,'summary'),key??'value');
      content.classList.add('structured-block');
    }
    row.append(content);
  };
  fields(documentContent,null,record.value);
  return true;
}

function renderDocument(body,format='md'){
  documentContent.className='';
  documentContent.replaceChildren();
  if(format==='json'){documentContent.textContent=body.content;return}
  const type=(body.content_type||'text/plain').split(';',1)[0];
  if(!renderStructuredDocument(body)&&!renderers.get(type)?.(body.content))documentContent.textContent=body.content;
  if(body.truncated)documentContent.append(document.createTextNode('\n\n[Preview truncated]'));
}

function documentLink(hit,format){
  const params=new URLSearchParams({document:hit.document_id});
  if(format)params.set('format',format);
  if(hit.source)params.set('source',hit.source);
  return '/ui/?'+params;
}

function updateRecordFormat(format){
  renderDocument(currentDocument,format);
  for(const [link,value] of [[recordJson,'json'],[recordMd,'md']]){
    link.href=documentLink(currentHit,value);
    link.setAttribute('aria-current',String(value===format));
  }
  history.replaceState(null,'',documentLink(currentHit,format));
}

function showMobileResults(showResults){
  workspace.classList.toggle('show-results',showResults);
  mobilePaneToggle.textContent=showResults?'>>':'<<';
  mobilePaneToggle.setAttribute('aria-label',showResults?'Show document':'Show search results');
}

async function search(){
  if(loading)return;
  loading=true;message('Searching…');pagination.hidden=true;
  try{
    const response=await fetch('/v1/search',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({mode,query,offset,limit:20})});
    const body=await response.json();
    if(!response.ok)throw new Error(body.error?.message||`HTTP ${response.status}`);
    results.replaceChildren();
    for(const hit of body.results){
      const item=document.createElement('article'),name=document.createElement('button'),meta=document.createElement('span'),path=document.createElement('span'),score=document.createElement('span');
      item.className='result';name.className='result-title result-preview';name.type='button';meta.className='result-meta';path.className='result-path';score.className='result-score';
      name.textContent=hit.title||titleFromPath(hit.path);path.textContent=parentFromPath(hit.path)||`Document ${hit.document_id}`;path.title=hit.path||'';score.textContent=`Score ${hit.score==null?'—':Number(hit.score).toFixed(2)}`;
      name.addEventListener('click',()=>showDocument(hit));
      if(hit.kind==='wiki'&&hit.external_id){const pageId=document.createElement('button');pageId.className='wiki-page-id result-preview';pageId.type='button';pageId.textContent=`Page ${hit.external_id}`;pageId.addEventListener('click',()=>showDocument(hit));meta.append(pageId)}else meta.append(path);
      if(hit.kind==='wiki'&&hit.url){const wikipedia=document.createElement('a');wikipedia.className='wiki-url';wikipedia.href=hit.url;wikipedia.target='_blank';wikipedia.rel='noopener';wikipedia.textContent='Wikipedia';meta.append(wikipedia)}
      meta.append(score);item.append(name,meta);results.append(item);
    }
    nextOffset=body.next_offset;previous.disabled=offset===0;next.disabled=!body.has_more;pageNumber.textContent=`Page ${Math.floor(offset/20)+1}`;pagination.hidden=!body.returned&&offset===0;
    message(`${body.returned} result${body.returned===1?'':'s'} · ${Number(body.took_ms).toFixed(2)} ms`);
    if(!body.returned)results.innerHTML='<p class="message">No results found.</p>';
  }catch(error){message(error.message,true)}finally{loading=false}
}

async function showDocument(hit){
  const searchStatus=status.textContent;
  message('Loading document…');
  try{
    const source=hit.source?`?source=${encodeURIComponent(hit.source)}`:'';
    const response=await fetch(`/v1/documents/${encodeURIComponent(hit.document_id)}${source}`),body=await response.json();
    if(!response.ok)throw new Error(body.error?.message||`HTTP ${response.status}`);
    currentDocument=body;currentHit=hit;
    const hasMarkdown=Boolean(structuredDocument(body));
    if(!hasMarkdown)history.replaceState(null,'',documentLink(hit));
    recordJson.hidden=!hasMarkdown;recordMd.hidden=!hasMarkdown;
    preview.hidden=false;mobilePaneToggle.hidden=false;workspace.classList.add('searched','with-preview');showMobileResults(false);previewTitle.textContent=body.title||hit.title||titleFromPath(hit.path);
    if(body.kind==='url'){
      documentContent.hidden=true;documentFrame.hidden=false;documentFrame.src=body.url;openLink.href=body.url;openLink.textContent='Open';
    }else{
      documentFrame.hidden=true;documentFrame.removeAttribute('src');documentContent.hidden=false;
      if(!hasMarkdown)renderDocument(body);
      if(body.kind==='wiki'){openLink.href=body.url;openLink.textContent='Wikipedia'}else{openLink.href=`/v1/documents/${encodeURIComponent(hit.document_id)}${source?source+'&':'?'}raw=1`;openLink.textContent=body.kind==='memory'?'Raw JSON':'Open'}
      if(hasMarkdown){
        updateRecordFormat(hit.format==='json'?'json':'md');
      }
    }
    openLink.hidden=hasMarkdown;message(searchStatus);
  }catch(error){message(error.message,true)}
}

form.addEventListener('submit',event=>{event.preventDefault();if(loading)return;query=queryInput.value.trim();mode=modeInput.value;if(query){workspace.classList.add('searched');offset=0;search()}});
for(const [link,format] of [[recordJson,'json'],[recordMd,'md']])link.addEventListener('click',event=>{
  if(event.button!==0||event.ctrlKey||event.metaKey||event.shiftKey||event.altKey)return;
  event.preventDefault();updateRecordFormat(format);
});
queryInput.addEventListener('keydown',event=>{if(event.key==='Enter'&&!event.isComposing){event.preventDefault();form.requestSubmit()}});
previous.addEventListener('click',()=>{offset=Math.max(0,offset-20);search()});
next.addEventListener('click',()=>{if(nextOffset!==null){offset=nextOffset;search()}});
mobilePaneToggle.addEventListener('click',()=>showMobileResults(!workspace.classList.contains('show-results')));
$('#close-preview').addEventListener('click',()=>{preview.hidden=true;mobilePaneToggle.hidden=true;workspace.classList.remove('with-preview','show-results');documentFrame.removeAttribute('src');history.replaceState(null,'','/ui/'+(query?'?q='+encodeURIComponent(query):''))});

const resizePreview=width=>{const maximum=Math.max(320,workspace.clientWidth-360-resizer.offsetWidth);const resolved=Math.max(320,Math.min(width,maximum));workspace.style.setProperty('--preview-width',`${resolved}px`);resizer.setAttribute('aria-valuenow',Math.round(resolved/workspace.clientWidth*100))};
let resizePointer=null;
resizer.addEventListener('pointerdown',event=>{resizePointer=event.pointerId;document.body.classList.add('resizing');event.preventDefault()});
window.addEventListener('pointermove',event=>{if(event.pointerId===resizePointer)resizePreview(workspace.getBoundingClientRect().right-event.clientX)});
const stopResize=event=>{if(event.pointerId===resizePointer){resizePointer=null;document.body.classList.remove('resizing')}};
window.addEventListener('pointerup',stopResize);
window.addEventListener('pointercancel',stopResize);
resizer.addEventListener('keydown',event=>{if(event.key==='ArrowLeft'||event.key==='ArrowRight'){event.preventDefault();resizePreview(preview.offsetWidth+(event.key==='ArrowLeft'?20:-20))}});

const initialParams=new URLSearchParams(location.search);
const initialQuery=initialParams.get('q');
if(initialQuery?.trim()){
  queryInput.value=initialQuery;
  form.requestSubmit();
}
const initialDocument=initialParams.get('document');
if(initialDocument&&/^[0-9]+$/.test(initialDocument)){
  showDocument({document_id:initialDocument,source:initialParams.get('source')||'',format:initialParams.get('format')});
}
