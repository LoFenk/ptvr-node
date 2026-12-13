'use strict';
const $ = s => document.querySelector(s);
const video = $('video'), canvas = $('canvas'), statusText = $('#state');
const flat = $('main').dataset.degrees === '0';
const half = $('main').dataset.degrees === '180', stereo = $('main').dataset.stereo === 'true';
$('#mode').textContent = flat ? '2D video' : (half ? '180°' : '360°') + (stereo ? ' · Left eye' : ' · Mono');
let player, closed=false;
function end(reason='Stopped') {
  if(closed)return;
  closed=true;
  player?.destroy();
  video.pause();
  video.removeAttribute('src');
  video.load();
  canvas.width=1;
  statusText.textContent=reason;
  for (const b of document.querySelectorAll('button')) b.disabled=true;
  fetch('end',{method:'POST',keepalive:true}).catch(()=>{});
}
$('#stop').onclick=()=>end();
window.addEventListener('pagehide',()=>end());
function panorama() {
  const gl=canvas.getContext('webgl2',{alpha:false, antialias:false,depth:false});
  if (!gl) throw Error('WebGL 2 is unavailable. Select VLC or FFplay.');
  const program=gl.createProgram();
  function shader(kind,src){
    const handle=gl.createShader(kind);
    gl.shaderSource(handle,'#version 300 es\n'+src);
    gl.compileShader(handle);
    if(!gl.getShaderParameter(handle,gl.COMPILE_STATUS)) throw Error(gl.getShaderInfoLog(handle));
    gl.attachShader(program,handle);
  }
  shader(gl.VERTEX_SHADER,`out vec2 ray;
    void main(){
      ray=vec2(gl_VertexID==1 ? 3.:-1.,gl_VertexID==2 ? 3.:-1.);
      gl_Position=vec4(ray,0.,1.);
    }`);
  shader(gl.FRAGMENT_SHADER,`precision highp float;
    in vec2 ray;
    uniform vec4 camera;
    uniform sampler2D image;
    uniform vec2 formatScale;
    out vec4 pixel;
    void main(){
      vec3 d=normalize(vec3(ray*vec2(camera.z,1.)*camera.w,1.));
      float c=cos(camera.y),s=sin(camera.y);
      vec2 yz=mat2(c,-s,s,c)*d.yz;
      float angle=atan(d.x,yz.y)+camera.x;
      float u=fract(angle/6.283185307+0.5);
      u=(u-0.5)*formatScale.x+0.5;
      if(u<0.0||u>1.0){pixel=vec4(0.025,0.04,0.06,1.);return;}
      float v=0.5-asin(clamp(yz.x,-1.0,1.0))/3.141592654;
      pixel=texture(image,vec2(clamp(u,0.0005,0.9995)*formatScale.y,v));
    }`);
  gl.linkProgram(program);
  if(!gl.getProgramParameter(program,gl.LINK_STATUS))throw Error(gl.getProgramInfoLog(program));
  gl.useProgram(program);
  const camera=gl.getUniformLocation(program,'camera');
  gl.uniform2f(gl.getUniformLocation(program,'formatScale'),half?2:1,stereo?.5:1);
  gl.bindTexture(gl.TEXTURE_2D,gl.createTexture());
  gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MIN_FILTER,gl.LINEAR);
  gl.texParameteri(gl.TEXTURE_2D,gl.TEXTURE_MAG_FILTER,gl.LINEAR);
  for(const axis of [gl.TEXTURE_WRAP_S,gl.TEXTURE_WRAP_T])gl.texParameteri(gl.TEXTURE_2D,axis,gl.CLAMP_TO_EDGE);
  let yaw=0,pitch=0,zoom=1,frame=false;
  function draw(){
    if(!frame||closed)return;
    const scale=Math.min(window.devicePixelRatio,2);
    const w=Math.max(1,Math.round(canvas.clientWidth*scale)),h=Math.max(1,Math.round(canvas.clientHeight*scale));
    if(canvas.width!==w||canvas.height!==h){canvas.width=w;canvas.height=h;}
    gl.viewport(0,0,w,h);
    gl.uniform4f(camera,yaw,pitch,w/h,zoom);
    gl.drawArrays(gl.TRIANGLES,0,3);
  }
  function tick(){
    if(closed)return;
    if(video.readyState>=2){
      gl.texImage2D(gl.TEXTURE_2D,0,gl.RGBA,gl.RGBA,gl.UNSIGNED_BYTE,video);
      frame=true;draw();
    }
    if(video.requestVideoFrameCallback) video.requestVideoFrameCallback(tick);
    else requestAnimationFrame(tick);
  }
  function move(dx,dy) {
    yaw+=dx;pitch=Math.max(-1.56,Math.min(1.56,pitch+dy));
    if(half)yaw=Math.max(-Math.PI/2,Math.min(Math.PI/2,yaw));
    draw();
  }
  canvas.onpointerdown=e=>{canvas.setPointerCapture(e.pointerId);canvas.focus();};
  canvas.onpointermove=e=>{if(canvas.hasPointerCapture(e.pointerId))move(-e.movementX*.004*zoom,e.movementY*.004*zoom);};
  canvas.onwheel=e=>{e.preventDefault();zoom=Math.max(.32,Math.min(1.25,zoom+e.deltaY*.001));draw();};
  canvas.onkeydown=e=>{
    const turns={ArrowUp:[0,.06],ArrowDown:[0,-.06],ArrowLeft:[-.06,0],ArrowRight:[.06,0]};
    if(turns[e.key]){move(...turns[e.key]);e.preventDefault();}
  };
  new ResizeObserver(draw).observe(canvas);
  $('#center').onclick=()=>{yaw=pitch=0;zoom=1;draw();};
  return tick;
}
function start() {
  const tick = flat ? null : panorama();
  $('#sound').onclick=()=>{video.muted=!video.muted;$('#sound').textContent=video.muted?'Unmute':'Mute';video.play().catch(()=>{});};
  $('#full').onclick=async()=>{if(document.fullscreenElement)await document.exitFullscreen();else await $('main').requestFullscreen();};
  document.onfullscreenchange=()=>{$('#full').textContent=document.fullscreenElement?'Exit fullscreen':'Fullscreen';};
  video.onplaying=()=>{statusText.textContent='Live';};
  video.onwaiting=()=>{if(!closed)statusText.textContent='Buffering…';};
  video.onloadedmetadata=()=>video.play().catch(()=>{statusText.textContent='Select Unmute to play';});
  const failure=()=>end('Stream unavailable. Check your balance and peer connection.');
  video.onerror=failure;
  if(video.canPlayType('application/vnd.apple.mpegurl')){
    video.src='live.m3u8';
  }else if(window.Hls?.isSupported()){
    player=new Hls({enableWorker:false,liveSyncDurationCount:3,backBufferLength:6,maxBufferLength:10});
    player.on(Hls.Events.ERROR,(_,data)=>{if(data.fatal)failure();});
    player.loadSource('live.m3u8');
    player.attachMedia(video);
  }else throw Error('This browser cannot play the live stream.');
  tick?.();
}
try{start();}catch(e){end(e.message);}
