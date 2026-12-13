// Test the actual CLI -> local HLS -> flat video or WebGL path with a disposable pair of peers.
const {chromium} = require('playwright-core')
const fs = require('node:fs')
const path = require('node:path')
const {execFileSync,spawn} = require('node:child_process')
const {tmpdir} = require('node:os')
const assert = require('node:assert/strict')
const binary = path.resolve(__dirname,'../target/release',process.platform==='win32'?'ptvr.exe':'ptvr')
const dir = fs.mkdtempSync(path.join(tmpdir(),'ptvr-ui-'))
const args=(profile,params)=>['--home',path.join(dir,profile),'--json',...params]
const run=(profile,...params)=>JSON.parse(execFileSync(binary,args(profile,params),{timeout:15000,encoding:'utf8'}))
const pause=ms=>new Promise(done=>setTimeout(done,ms))
async function until(fn){
 for(let i=0;i<90;i++){const result=fn();if(result)return result;await pause(250)}
 throw Error('timed out')
}
const children=[]
async function node(profile,...params){
 const child=spawn(binary,args(profile,['node','run','--init',...params]),{stdio:['ignore','ignore','inherit']})
 children.push({profile,child})
 await until(()=>fs.existsSync(path.join(dir,profile,'api.json')))
 return until(()=>run(profile,'status').addresses[0])
}
async function test(){
 let browser
 try{
  const publisher=await node('publisher','--test-credit','1GB')
  await node('viewer','--peer',publisher)
  browser=await chromium.launch({executablePath:process.env.CHROME_PATH,headless:true,args:['--enable-unsafe-swiftshader','--no-first-run','--disable-background-networking']})
  for(const [projection,layout] of [['flat','mono'],['360','mono'],['180','mono'],['180','sbs-lr']]){
   const page=await browser.newPage({viewport:{width:1120,height:660}})
   const errors=[]
   page.on('pageerror',err=>errors.push(err.message))
   page.on('console',msg=>{if(msg.type()==='error')console.error(msg.text())})
   const {id}=run('publisher','stream','start','--title','Lab video','--projection',projection,'--layout',layout,'--width','960','--mbps','2','--test-pattern','--confirm-live')
   await until(()=>run('viewer','search','--projection',projection).streams.find(s=>s.id===id&&s.segments>=4))
   const {player}=run('viewer','watch',id,'--max-spend','50MB','--player','url','--yes')
   await page.goto(player)
   try{
    await page.waitForFunction(()=>document.querySelector('#state').textContent==='Live'&&document.querySelector('video').videoWidth>0,null,{timeout:18000})
    const time=await page.locator('video').evaluate(v=>v.currentTime)
    if(projection==='flat'){
     assert(await page.locator('video').isVisible())
     assert(await page.locator('canvas').isHidden())
     assert(await page.locator('#center').isHidden())
     assert.deepEqual(await page.locator('video').evaluate(v=>[v.videoWidth,v.videoHeight]),[960,540])
    }else{
     await page.mouse.move(370,270);await page.mouse.down();await page.mouse.move(600,320,{steps:10});await page.mouse.up()
     await page.locator('#center').click()
    }
    await pause(2600)
    assert(await page.locator('video').evaluate(v=>v.currentTime)>time+1)
    if(projection!=='flat')assert.equal(await page.locator('canvas').evaluate(c=>c.getContext('webgl2').getError()),0)
    assert.deepEqual(errors,[])
    await page.screenshot({path:path.join(process.env.PTVR_TEST_OUTPUT||dir,projection+layout+'.png')})
    await page.locator('#stop').click()
    await until(()=>run('viewer','status').viewing===null)
    console.log('PASS browser playback and stop',projection,layout)
   }catch(e){
    console.error('Player state',await page.locator('#state').innerText(),errors)
    throw e
   }finally{run('publisher','stream','stop');await page.close()}
   await until(()=>!run('publisher','status').capture)
  }
 }finally{
  if(browser)await browser.close()
  for(const {profile,child} of children.reverse()){
   if(child.exitCode!==null)continue
   try{run(profile,'node','stop')}catch{child.kill()}
   await Promise.race([new Promise(done=>child.once('exit',done)),pause(1500)])
  }
  fs.rmSync(dir,{recursive:true,force:true})
 }
}
test().catch(err=>{console.error(err);process.exitCode=1})
