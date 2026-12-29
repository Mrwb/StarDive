// Only local island assets and a fake native bridge. No devices or accounts.
const {chromium}=require("playwright");
const assert=require("node:assert/strict");
const path=require("node:path");
(async()=>{
  const browser=await chromium.launch({channel:process.platform==="win32"?"msedge":"chrome",headless:true});
  try{
    for(const corner of [false,true])for(const via of ["reply","cancel"])for(const mode of ["drive","background"]){
      const page=await browser.newPage({viewport:{width:540,height:82}});
      page.setDefaultTimeout(5000);
      const errors=[];
      page.on("pageerror",e=>errors.push(e.message));
      await page.route("**/*",route=>{
        const u=new URL(route.request().url());
        if(u.hostname!=="island.invalid"||!["/island.html","/surface.js","/island.js","/app.js","/style.css","/mark.png"].includes(u.pathname))return route.abort();
        return route.fulfill({path:path.resolve(__dirname,"../ui",u.pathname.slice(1))});
      });
      await page.addInitScript(({mode,via,corner})=>{
        localStorage.prefs=JSON.stringify({mode,provider:"raixis",speech:"raixis-live",scope:"screen",target:"pointer",label:"开始共享时鼠标所在屏幕"});
        window.calls=[];window.released=0;window.card=null;
        const listeners=new Map();
        const listen=async(name,fn)=>{listeners.set(name,fn);return ()=>listeners.delete(name);};
        window.__TAURI__={event:{listen},core:{invoke:async(name,args)=>{
          if(name==="official_build"||name==="confirmation_default")return true;
          if(name==="answer_available")return corner;
          if(name==="answer_publish"){window.card=args.card;return;}
          if(name==="native_mic_start")return {ok:true};
          if(name==="native_mic_stop")window.released++;
          if(name==="request"&&["task","live"].includes(args.req.op)){
            calls.push(args.req.op);
            const payload=args.req.op==="task"?"已停止：权限较高，切回普通窗口后重新提交":
              "已停止：桌面切换或锁定，返回后重新提交";
            if(via==="reply")throw payload;
            listeners.get("cancel")({payload});
            // A late progress event and successful result must not replace the reason.
            listeners.get("progress")({payload:{event:"answer",text:"stale"}});
            return {text:"stale"};
          }
        }}};
      },{mode,via,corner});
      await page.goto("https://island.invalid/island.html");
      await page.locator(".pill").hover();
      await page.click("#keyboard");
      await page.fill("#prompt","synthetic");
      await page.press("#prompt","Enter");
      for(const op of ["task","live"]){
        if(op==="live"){
          await page.locator(".pill").hover();
          await page.click("#mic");
        }
        const hint=op==="task"?"权限较高，切回普通窗口后重新提交":"桌面切换或锁定，返回后重新提交";
        await page.waitForFunction(op=>calls.includes(op)&&localStorage.state==="待命",op);
        await page.mouse.move(0,0);
        await page.waitForFunction(()=>localStorage.state==="待命"&&!document.querySelector("#keyboard").disabled);
        assert.equal(await page.isEnabled("#keyboard"),true);
        if(corner){
          const card=await page.evaluate(()=>window.card);
          assert.equal(card?.kind,"problem");
          assert.equal(card.text,"已停止："+hint);
        }else{
          assert.equal(await page.innerText("#caption strong"),"已停止");
          assert.equal(await page.innerText("#caption small"),hint);
          assert.equal(await page.locator("#caption small").evaluate(e=>e.scrollWidth<=e.clientWidth),true,"recovery hint clipped");
          if(process.argv[2])await page.screenshot({path:path.resolve(process.argv[2],mode+"-"+op+"-"+via+".png")});
        }
      }
      assert.deepEqual(await page.evaluate(()=>[calls,released]),[["task","live"],1]);
      assert.deepEqual(errors,[]);
      await page.close();
    }
    console.log("PASS desktop guard task/live, PR02 cancel and late reply, both modes, no replay, mic closed");
  }finally{await browser.close();}
})().catch(e=>{console.error(e);process.exitCode=1;});
